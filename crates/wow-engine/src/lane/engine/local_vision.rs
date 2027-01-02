//! Bounded, advisory local-geometry history for ordinary grounded travel.
//! The sensor never owns movement, searches for routes, or authorizes a step.
use std::{collections::VecDeque, sync::Arc, time::Instant};
use tokio::task::JoinHandle;
use wow_domain::{
    EntityId, MissionRevision, MovementEpoch, MovementId, OwnershipGeneration, PermissionRevision,
    StateRevision, ValidityStamp, Vec3, WorkerGeneration, WorldPosition,
};
use wow_navigation::environment::{EnvironmentTables, LocalEnvironmentEvidence};
use wow_navigation::{
    MovementController, VisionAssetEvidence,
    detour::{
        LocalVisionFrame, VISION_MAX_FACING_DELTA as MAX_FACING_DELTA,
        VISION_UPDATE_INTERVAL as SAMPLE_INTERVAL, VisionDirectionalReason,
    },
};
use wow_policy::questing::tasks::QuestWorkId;
use wow_state::position::MovementProvenance;

const HISTORY_CAPACITY: usize = 10;
const STATIC_BLOCK_MEMORY_CAPACITY: usize = 32;
// Match one near-field ray, never a whole side of the fan. Compare in
// world space so a turn does not move the obstruction with the camera.
const BLOCK_HEADING_COS: f32 = 0.996_194_7; // cos(5 degrees)
const BLOCK_LATERAL_YARDS: f32 = 0.25;
const BLOCK_FLOOR_YARDS: f32 = 0.5;

#[derive(Clone, Copy, Debug)]
struct StaticBlock {
    start: Vec3,
    end: Vec3,
    heading: f32,
}

impl StaticBlock {
    // The whole blocked sample interval must be covered. A short clear
    // approach or a parallel passage cannot disprove a distant obstruction.
    fn covered_by(
        self,
        origin: Vec3,
        heading: f32,
        reach: f32,
        height_at: impl Fn(f32) -> Option<f32>,
    ) -> bool {
        if (heading - self.heading).cos() < BLOCK_HEADING_COS {
            return false;
        }
        let (sin, cos) = heading.sin_cos();
        let along = |point: Vec3| (point.x - origin.x) * cos + (point.y - origin.y) * sin;
        let across = |point: Vec3| ((point.y - origin.y) * cos - (point.x - origin.x) * sin).abs();
        // Match the candidate height at this sampled interval, not at the
        // distant destination. A planar match alone cannot exclude a ramp.
        let same_height = |p: Vec3| {
            height_at(along(p).clamp(0., reach))
                .is_some_and(|z| (z - p.z).abs() <= BLOCK_FLOOR_YARDS)
        };
        along(self.start) >= -0.01
            && along(self.end) <= reach + 0.01
            && across(self.start) <= BLOCK_LATERAL_YARDS
            && across(self.end) <= BLOCK_LATERAL_YARDS
            && same_height(self.start)
            && same_height(self.end)
    }

    fn blocks(self, origin: Vec3, point: Vec3) -> bool {
        let dx = point.x - origin.x;
        let dy = point.y - origin.y;
        let reach = dx.hypot(dy);
        reach > 0.
            && self.covered_by(origin, dy.atan2(dx), reach, |along| {
                Some(origin.z + along * (point.z - origin.z) / reach)
            })
    }
}

#[derive(Clone, Default)]
pub(super) struct StaticBlocks {
    // Oldest proof first. Re-observation moves a segment to the back.
    segments: VecDeque<StaticBlock>,
    source: Option<(u32, Vec3, Arc<VisionAssetEvidence>)>,
}

impl StaticBlocks {
    pub(super) fn select_objective(&mut self, map: u32, destination: Vec3) {
        if self
            .source
            .as_ref()
            .is_some_and(|(m, goal, _)| *m != map || *goal != destination)
        {
            *self = Self::default();
        }
    }

    fn record(
        &mut self,
        frame: &LocalVisionFrame,
        destination: Vec3,
        assets: &VisionAssetEvidence,
    ) {
        self.select_objective(frame.origin.map, destination);
        if !assets.current() {
            *self = Self::default();
            return;
        }
        if assets.origin_surface().is_none() {
            return;
        }
        if let Some((_, _, prior)) = &mut self.source
            && !Arc::make_mut(prior).include_current_survey(assets)
        {
            *self = Self::default();
        }
        self.observe(frame);
        if self.segments.is_empty() {
            self.source = None;
        } else {
            self.source
                .get_or_insert_with(|| (frame.origin.map, destination, Arc::new(assets.clone())));
        }
    }

    fn observe(&mut self, frame: &LocalVisionFrame) {
        use wow_navigation::detour::{VISION_NEAR_RADII, VisionCell};
        let Some(z) = frame.physical_anchor_z else {
            return;
        };
        let origin = Vec3 {
            z,
            ..frame.origin.point
        };
        let rays = frame.directional_evidence();
        // Clear only old evidence, before inserting this scan's obstructions.
        // checked_depth_yards ends at the last contiguous verified clear cell.
        self.segments.retain(|block| {
            !rays.iter().enumerate().any(|(col, ray)| {
                ray.checked_depth_yards > 0.
                    && block.covered_by(origin, ray.heading, ray.checked_depth_yards, |dist| {
                        let row = VISION_NEAR_RADII.partition_point(|r| *r < dist);
                        let end = *VISION_NEAR_RADII.get(row)?;
                        let end_z = frame.ground_heights[row][col]?;
                        let (start, start_z) = if row == 0 {
                            (0., origin.z)
                        } else {
                            (
                                VISION_NEAR_RADII[row - 1],
                                frame.ground_heights[row - 1][col]?,
                            )
                        };
                        Some(start_z + (end_z - start_z) * (dist - start) / (end - start))
                    })
            })
        });
        for (column, ray) in rays.iter().enumerate() {
            if !matches!(
                ray.reason,
                VisionDirectionalReason::StaticObstruction
                    | VisionDirectionalReason::UnsupportedGround
                    | VisionDirectionalReason::UnsafeElevation
            ) {
                continue;
            }
            let row = VISION_NEAR_RADII.partition_point(|r| *r <= ray.checked_depth_yards);
            let Some(&depth) = VISION_NEAR_RADII.get(row) else {
                continue;
            };
            if matches!(
                frame.cells[row][column],
                VisionCell::Unknown | VisionCell::Occluded
            ) {
                continue;
            }
            // Never turn a missing/ambiguous floor into a level obstacle at
            // the observer's Z. Retain the actual endpoints of this interval.
            let Some(end_z) = frame.ground_heights[row][column] else {
                continue;
            };
            let start_z = if row == 0 {
                origin.z
            } else {
                let Some(z) = frame.ground_heights[row - 1][column] else {
                    continue;
                };
                z
            };
            if !start_z.is_finite() || !end_z.is_finite() {
                continue;
            }
            let (sin, cos) = ray.heading.sin_cos();
            let at = |r: f32, z: f32| Vec3::new(origin.x + cos * r, origin.y + sin * r, z);
            let block = StaticBlock {
                start: at(ray.checked_depth_yards, start_z),
                end: at(depth, end_z),
                heading: ray.heading,
            };
            self.segments.retain(|old| {
                !(old.end.distance(block.end) <= BLOCK_LATERAL_YARDS
                    && (old.heading - block.heading).cos() >= BLOCK_HEADING_COS)
            });
            if self.segments.len() == STATIC_BLOCK_MEMORY_CAPACITY {
                self.segments.pop_front();
            }
            self.segments.push_back(block);
        }
    }

    /// Supplemental candidates must be distinct from the current proven
    /// rejected rays. Unlike ordinary evidence refresh, do not choose an
    /// oldest rejected direction when there is no safe alternative.
    pub(super) fn rejects(&self, origin: WorldPosition, point: Vec3) -> bool {
        self.source.as_ref().is_some_and(|(map, _, assets)| {
            *map == origin.map
                && assets.current()
                && self
                    .segments
                    .iter()
                    .any(|block| block.blocks(origin.point, point))
        })
    }

    pub(super) fn record_supplemental(&mut self, frame: &LocalVisionFrame, goal: Vec3) {
        if let Some(assets) = frame.assets.as_ref() {
            self.record(frame, goal, assets);
        }
    }

    /// Only narrow the planner's existing choices. If all are remembered,
    /// offer one oldest matching direction for normal validation.
    pub(super) fn filter<T>(
        &self,
        origin: WorldPosition,
        candidates: &mut Vec<T>,
        point: impl Fn(&T) -> Vec3,
    ) {
        let Some((map, _, assets)) = &self.source else {
            return;
        };
        if *map != origin.map || candidates.len() < 2 || !assets.current() {
            return;
        }
        self.retain_candidates(origin.point, candidates, point);
    }

    fn retain_candidates<T>(
        &self,
        origin: Vec3,
        candidates: &mut Vec<T>,
        point: impl Fn(&T) -> Vec3,
    ) {
        let matched = |item: &T| {
            self.segments
                .iter()
                .position(|block| block.blocks(origin, point(item)))
        };
        // None sorts before Some. If even one candidate is clear, retain
        // all such candidates in the planner's original priority order.
        let oldest = candidates
            .iter()
            .enumerate()
            .map(|(index, item)| (matched(item), index))
            .min();
        let mut index = 0;
        candidates.retain(|item| {
            let keep = match oldest {
                Some((Some(_), retry)) => retry == index,
                _ => matched(item).is_none(),
            };
            index += 1;
            keep
        });
    }
}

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

/// Identity of an already validated owned stop, not a new pose grant. The
/// context separately carries exact actual pose/provenance and owner scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct StationaryVisionKey {
    pub(super) stop_started: Instant,
    pub(super) stop_client_time: u32,
    pub(super) settled_client_time: u32,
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
    /// Independent ordinary survey; anchored specialized sampling remains route-specific.
    pub(super) independent: bool,
    pub(super) goal: Vec3,
    pub(super) semantic_destination: WorldPosition,
    pub(super) acceptable_range: f32,
    /// Exact existing owned-stop proof, only for a new geometry survey of an
    /// unchanged accepted stationary pose. Never a refreshed pose timestamp.
    pub(super) stationary: Option<StationaryVisionKey>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum VisionRouteState {
    Planning,
    Progressing,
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
    assets: Option<VisionAssetEvidence>,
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
    assets: Option<VisionAssetEvidence>,
    #[cfg(test)]
    synthetic_source: bool,
    environment: Option<LocalEnvironmentEvidence>,
    giver_environment: Option<LocalEnvironmentEvidence>,
}

impl VisionRecord {
    fn source_status(&self) -> Option<&'static str> {
        if !self.request.context.independent {
            return None;
        }
        #[cfg(test)]
        if self.synthetic_source {
            return None;
        }
        match self.assets.as_ref() {
            None => Some("asset_evidence_missing"),
            Some(assets) if !assets.current() => Some("asset_changed"),
            Some(_) => None,
        }
    }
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
    AssetMissing,
    AssetChanged,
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
            Self::AssetMissing => "asset_evidence_missing",
            Self::AssetChanged => "asset_changed",
        }
    }
}

/// Single existing per-lane sensor slot, including a blocking supplemental
/// survey. Cancellation cannot free the slot until the worker drops its
/// lease; this prevents a new owner from overlapping an undrained scan.
#[derive(Debug)]
pub(super) struct VisionScanLease(Arc<std::sync::atomic::AtomicBool>);

impl Drop for VisionScanLease {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

pub(super) struct LocalVisionHistory {
    context: Option<VisionContext>,
    frames: VecDeque<VisionRecord>,
    pub(super) static_blocks: StaticBlocks,
    next_sequence: u64,
    last_request: Option<VisionRequest>,
    pending: Option<VisionRequest>,
    job: Option<VisionJob>,
    sensor_slot: Arc<std::sync::atomic::AtomicBool>,
    last_scan_outcome: Option<(u64, &'static str, u128)>,
    last_invalidation: Option<&'static str>,
}

impl Default for LocalVisionHistory {
    fn default() -> Self {
        Self {
            context: None,
            frames: VecDeque::with_capacity(HISTORY_CAPACITY),
            static_blocks: StaticBlocks::default(),
            next_sequence: 1,
            last_request: None,
            pending: None,
            job: None,
            sensor_slot: Default::default(),
            last_scan_outcome: None,
            last_invalidation: None,
        }
    }
}

impl LocalVisionHistory {
    /// Invalidate evidence and request tokens, but retain the outstanding job
    /// until drained and the cadence of its exact survey scope.
    /// A running blocking task cannot be reliably interrupted by abort().
    pub(super) fn clear(&mut self) {
        self.static_blocks = StaticBlocks::default();
        self.discard_frames();
    }

    pub(super) fn discard_frames(&mut self) {
        self.clear_with_reason("explicit_invalidation");
    }

    fn clear_with_reason(&mut self, reason: &'static str) {
        if self.context.is_some() || self.pending.is_some() || !self.frames.is_empty() {
            self.last_invalidation = Some(reason);
            tracing::trace!(reason, "local vision evidence invalidated");
        }
        self.context = None;
        self.frames.clear();
        self.pending = None;
    }

    pub(super) fn try_scan_slot(&self) -> Option<Arc<VisionScanLease>> {
        self.sensor_slot
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .ok()?;
        Some(Arc::new(VisionScanLease(Arc::clone(&self.sensor_slot))))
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
        self.update_with_policy(controller, context, environment_request, false)
            .await;
    }

    /// One normal scan for an exact stationary turn scope. Do not launch a
    /// replacement scan while the actor compares the completed observation.
    pub(super) async fn update_once(
        &mut self,
        controller: &MovementController,
        context: VisionContext,
        environment_request: EnvironmentRequest,
    ) {
        self.update_with_policy(controller, context, environment_request, true)
            .await;
    }

    async fn update_with_policy(
        &mut self,
        controller: &MovementController,
        context: VisionContext,
        environment_request: EnvironmentRequest,
        once: bool,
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
        if self.job.is_some()
            || (once
                && self
                    .last_request
                    .is_some_and(|r| same_survey_context(r.context, context)))
        {
            return;
        }
        let Some(lease) = self.try_scan_slot() else {
            return;
        };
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
                    let _lease = lease;
                    // Preserve existing mount-sample order and frame work.
                    let mut environment = environment_request
                        .travel
                        .then_some(environment_request.tables)
                        .flatten()
                        .map(|tables| controller.local_environment(origin, tables));
                    let (frame, assets) = if request.context.independent {
                        controller
                            .sample_independent_local_vision(origin, facing)
                            .map_or((None, None), |(frame, assets)| (Some(frame), assets))
                    } else {
                        let frame = controller.sample_local_vision_for_route(
                            origin,
                            facing,
                            route_revision,
                        );
                        let assets = frame.as_ref().and_then(|frame| frame.assets.clone());
                        (frame, assets)
                    };
                    // At most one additional player and one giver environment
                    // query belong to this bounded advisory job. Neither owns movement.
                    if !environment_request.travel && request.giver.is_some() {
                        environment = environment_request
                            .tables
                            .map(|tables| controller.local_environment(origin, tables));
                    }
                    let giver_environment =
                        environment_request
                            .tables
                            .zip(request.giver)
                            .map(|(tables, giver)| {
                                controller.local_environment(giver.position, tables)
                            });
                    VisionScan {
                        frame,
                        assets,
                        environment,
                        giver_environment,
                    }
                }),
            });
        }
    }

    /// A healthy ordinary revision rollover invalidates route-specific
    /// interpretations, never compatible source independent geometry.
    pub(super) fn retain_independent(&mut self) {
        if self.context.is_none_or(|context| !context.independent) {
            self.discard_frames();
        }
    }

    fn refresh_context(&mut self, context: VisionContext, now: Instant) -> bool {
        self.static_blocks
            .select_objective(context.origin.map, context.semantic_destination.point);
        if !context_valid(context, now) {
            self.clear_with_reason("invalid_pose_or_evidence_order");
            return false;
        }
        if let Some(reason) = self
            .context
            .and_then(|previous| survey_context_mismatch(previous, context))
        {
            self.clear_with_reason(reason);
        } else if self
            .context
            .is_some_and(|previous| previous.owner.route_revision != context.owner.route_revision)
        {
            let previous_frames = self.frames.len();
            self.frames.retain(|record| {
                record.request.context.independent
                    && same_survey_context(record.request.context, context)
                    && record.source_status().is_none()
            });
            if previous_frames > 0 && self.frames.is_empty() {
                self.last_invalidation = Some("revision_frame_asset_or_pose_changed");
            }
        }
        self.context = Some(context);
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
            || self.job.is_some()
            || self.last_request.is_some_and(|previous| {
                same_survey_context(previous.context, context)
                    && now
                        .checked_duration_since(previous.requested_at)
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
        self.last_request = Some(request);
        self.pending = Some(request);
        tracing::trace!(sequence=request.sequence, owner=?context.owner, origin=?context.origin, goal=?context.goal, independent=context.independent, stationary=context.stationary.is_some(), "local vision scan requested");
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
            assets,
            environment,
            giver_environment,
        } = scan;
        if self
            .pending
            .is_none_or(|expected| expected.sequence != request.sequence)
        {
            self.last_scan_outcome = Some((
                request.sequence,
                "request_invalidated",
                now.saturating_duration_since(request.requested_at)
                    .as_millis(),
            ));
            tracing::trace!(
                sequence = request.sequence,
                reason = "request_invalidated",
                "local vision scan completed"
            );
            return false;
        }
        self.pending = None;
        if !self.refresh_context(current, now)
            || !same_survey_context(request.context, current)
            || current.position_observed_at < request.context.position_observed_at
            || !observed_before(request.requested_at, now)
        {
            self.frames.clear();
            self.last_scan_outcome = Some((
                request.sequence,
                "context_or_request_order",
                now.saturating_duration_since(request.requested_at)
                    .as_millis(),
            ));
            tracing::trace!(
                sequence = request.sequence,
                reason = "context_or_request_order",
                "local vision scan completed"
            );
            return false;
        }
        // Include time queued for a blocking thread, not just scan time. A
        // failed, stale or mismatched result is a gap rather than a blockage.
        let returned = frame.is_some();
        let frame = frame.filter(|frame| {
            frame.sampled_at >= request.requested_at
                && observed_before(frame.sampled_at, now)
                && (request.context.stationary.is_some()
                    || observed_before(request.context.position_observed_at, frame.sampled_at))
                && (request.context.owner.route_revision == current.owner.route_revision
                    || assets.as_ref().is_some_and(VisionAssetEvidence::current))
                && frame.origin == request.context.origin
                && facing_matches(frame.facing, request.context.facing)
                && frame_matches_current(frame, now, current.origin, current.facing)
        });
        if self.frames.len() == HISTORY_CAPACITY {
            self.frames.pop_front();
        }
        let reason = if frame.is_some() {
            "available"
        } else if returned {
            "frame_context_asset_or_order"
        } else {
            "sampler_returned_none"
        };
        self.last_scan_outcome = Some((
            request.sequence,
            reason,
            now.saturating_duration_since(request.requested_at)
                .as_millis(),
        ));
        tracing::trace!(
            sequence = request.sequence,
            reason,
            elapsed_ms = now
                .saturating_duration_since(request.requested_at)
                .as_millis(),
            independent = request.context.independent,
            "local vision scan completed"
        );
        if let (Some(frame), Some(assets)) = (&frame, &assets) {
            self.static_blocks
                .record(frame, current.semantic_destination.point, assets);
        }
        self.frames.push_back(VisionRecord {
            request,
            frame,
            assets,
            #[cfg(test)]
            synthetic_source: false,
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
        let recorded = self
            .begin_sample(context, requested_at)
            .is_some_and(|request| self.record(request, context, now, frame));
        // Explicit synthetic frames in existing scheduler tests substitute a
        // deterministic source proof; production records never use this path.
        if recorded && let Some(record) = self.frames.back_mut() {
            record.synthetic_source = true;
        }
        recorded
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
                && same_survey_context(job.request.context, current)
                && observed_before(job.request.requested_at, now)
            {
                VisionSampleStatus::Pending
            } else {
                VisionSampleStatus::InvalidatedSample
            }
        } else if let Some(record) = self.frames.back() {
            if record.frame.is_none() {
                VisionSampleStatus::UnavailableSample
            } else {
                match record.source_status() {
                    Some("asset_evidence_missing") => VisionSampleStatus::AssetMissing,
                    Some(_) => VisionSampleStatus::AssetChanged,
                    None => VisionSampleStatus::StaleSample,
                }
            }
        } else {
            VisionSampleStatus::NoSample
        };
        (status, age_ms)
    }

    pub(super) fn scan_diagnostic(&self, now: Instant) -> serde_json::Value {
        serde_json::json!({"last_invalidation":self.last_invalidation,"pending_sequence":self.pending.map(|request|request.sequence),
            "pending_ms":self.pending.map(|request|now.saturating_duration_since(request.requested_at).as_millis()),
            "last_completed":self.last_scan_outcome.map(|(sequence,reason,elapsed_ms)|serde_json::json!({"sequence":sequence,"reason":reason,"elapsed_ms":elapsed_ms})),
            "last_frame_sequence":self.frames.back().map(|record|record.request.sequence),
            "last_frame_age_ms":self.latest().map(|frame|now.saturating_duration_since(frame.sampled_at).as_millis()),
        })
    }

    pub(super) fn latest(&self) -> Option<&LocalVisionFrame> {
        self.frames.back()?.frame.as_ref()
    }

    /// Only the first in-flight observation at this exact survey scope can
    /// defer ordinary route admission. Bound the sensor operation, not the
    /// movement or a retry. A failed scan remains a record, so a later poll
    /// cannot extend this allowance by starting the same survey again.
    pub(super) fn initial_sample_pending(&self, current: VisionContext, now: Instant) -> bool {
        self.frames.is_empty()
            && context_valid(current, now)
            && self.pending.is_some_and(|request| {
                same_survey_context(request.context, current)
                    && current.position_observed_at >= request.context.position_observed_at
                    && now
                        .checked_duration_since(request.requested_at)
                        .is_some_and(|elapsed| elapsed < SAMPLE_INTERVAL)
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
        if current.stationary.is_some() {
            return None;
        }
        self.latest_fresh(current, now)?;
        let record = self.frames.back()?;
        if !same_context(record.request.context, current) {
            return None;
        }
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
            || !observed_before(record.request.requested_at, now)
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
            && same_survey_context(record.request.context, current)
            && current.position_observed_at >= record.request.context.position_observed_at
            && observed_before(record.request.requested_at, now)
            && record.source_status().is_none()
            && frame_matches_current(frame, now, current.origin, current.facing))
        .then_some((frame, record.request.context.position_provenance))
    }

    pub(super) fn repair_source(
        &self,
        current: VisionContext,
        now: Instant,
    ) -> Option<super::ground_history::VisionRepairSource> {
        self.latest_fresh(current, now)?;
        let record = self.frames.back()?;
        #[cfg(test)]
        if record.synthetic_source {
            return Some(super::ground_history::VisionRepairSource::Synthetic);
        }
        record
            .assets
            .as_ref()
            .filter(|assets| assets.current() && assets.origin_surface().is_some())
            .cloned()
            .map(super::ground_history::VisionRepairSource::Assets)
    }

    /// Check fresh evidence to ask the existing route planner for a
    /// new safe path. Only a caller-confirmed failed route may act
    /// on this advisory evidence. A progressing or pending route always wins.
    fn replan_allowed(
        &mut self,
        current: VisionContext,
        now: Instant,
        route_state: VisionRouteState,
        last_progress_at: Instant,
    ) -> bool {
        self.refresh_context(current, now)
            && route_state == VisionRouteState::Failed
            && last_progress_at <= now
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
            _ if frame
                .verified_opening_candidates_toward(current.goal)
                .is_empty() =>
            {
                "no_verified_opening"
            }
            _ => "verified_opening_not_admitted",
        }
    }

    /// A fresh exact collision is stronger than two advisory blocked scans.
    /// Still require a fresh connected opening.
    pub(super) fn should_replan_exact_obstruction(
        &mut self,
        current: VisionContext,
        now: Instant,
        last_progress_at: Instant,
    ) -> bool {
        if !self.replan_allowed(current, now, VisionRouteState::Failed, last_progress_at)
            || !self.latest_fresh(current, now).is_some_and(|(frame, _)| {
                !frame
                    .verified_opening_candidates_toward(current.goal)
                    .is_empty()
            })
            || self
                .frames
                .back()
                .is_none_or(|record| !same_context(record.request.context, current))
        {
            return false;
        }
        true
    }

    /// The exact step's known missing start polygon admits a bounded search,
    /// not movement. Physical WMO and connected landing proof are checked by
    /// the route worker.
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
            || self
                .frames
                .back()
                .is_none_or(|record| !same_context(record.request.context, current))
            || !self.latest_fresh(current, now).is_some_and(|(frame, _)| {
                matches!(
                    frame.origin_support,
                    VisionOriginSupport::Navmesh | VisionOriginSupport::VerifiedContact
                ) && frame
                    .verified_opening_candidates_toward(current.goal)
                    .is_empty()
            })
        {
            return false;
        }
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
                && observed_before(record.request.requested_at, now)
                && same_context(record.request.context, current)
                && same_survey_context(record.request.context, current)
                && record.source_status().is_none()
                && current.position_observed_at >= record.request.context.position_observed_at
                && frame_matches_current(frame, now, current.origin, current.facing)
                && frame.verified_heading_blocked(current.facing)
        };
        if newer.request.sequence == older.request.sequence
            || newer.request.requested_at <= older.request.requested_at
            || !same_context(newer.request.context, older.request.context)
            || !verified(older, older_frame)
            || !verified(newer, newer_frame)
            || older_frame.sampled_at >= newer_frame.sampled_at
        {
            return false;
        }
        true
    }
}

fn observed_before(then: Instant, now: Instant) -> bool {
    then <= now
}

fn frame_matches_current(
    frame: &LocalVisionFrame,
    now: Instant,
    origin: WorldPosition,
    facing: f32,
) -> bool {
    #[cfg(test)]
    if frame.assets.is_none() {
        // Explicit synthetic frames substitute fixture geometry only in unit
        // tests; the independent record source check remains separate.
        return frame.geometry_scope_matches(now, origin, facing);
    }
    frame.is_fresh(now, origin, facing)
}

fn context_valid(context: VisionContext, now: Instant) -> bool {
    context.owner.mover != EntityId(0)
        && context.origin.point.is_finite()
        && context.facing.is_finite()
        && context.position_provenance != MovementProvenance::Unknown
        && (context.stationary.is_some() || observed_before(context.position_observed_at, now))
}

fn facing_matches(left: f32, right: f32) -> bool {
    let delta = (left - right + std::f32::consts::PI).rem_euclid(std::f32::consts::TAU)
        - std::f32::consts::PI;
    delta.is_finite() && delta.abs() <= MAX_FACING_DELTA
}

fn same_context(left: VisionContext, right: VisionContext) -> bool {
    left.owner == right.owner
        && left.goal == right.goal
        && left.semantic_destination == right.semantic_destination
        && left.acceptable_range == right.acceptable_range
        && left.stationary == right.stationary
        && left.independent == right.independent
        && left.origin.map == right.origin.map
        && left.origin.point == right.origin.point
        && facing_matches(left.facing, right.facing)
}

fn same_survey_context(left: VisionContext, right: VisionContext) -> bool {
    survey_context_mismatch(left, right).is_none()
}

fn survey_context_mismatch(left: VisionContext, right: VisionContext) -> Option<&'static str> {
    let independent = left.independent && right.independent;
    let mut owner = left.owner;
    if independent {
        owner.route_revision = right.owner.route_revision;
    }
    if owner != right.owner {
        return Some("owner_or_anchored_revision_changed");
    }
    if left.goal != right.goal
        || left.semantic_destination != right.semantic_destination
        || left.acceptable_range != right.acceptable_range
    {
        return Some("goal_changed");
    }
    if left.stationary != right.stationary || left.independent != right.independent {
        return Some("pose_basis_or_survey_scope_changed");
    }
    if left.origin.map != right.origin.map {
        return Some("map_changed");
    }
    if independent && (left.origin.point.z - right.origin.point.z).abs() > 0.25 {
        return Some("floor_changed");
    }
    if left.origin.point != right.origin.point {
        return Some("origin_shift");
    }
    if !facing_matches(left.facing, right.facing) {
        return Some("heading_changed");
    }
    None
}

#[cfg(test)]
mod tests {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(1); // former cutoff, regression input only
    use super::*;
    use std::time::Duration;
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
            independent: false,
            goal: Vec3::new(10., 0., 0.),
            semantic_destination: WorldPosition {
                map: 1,
                point: Vec3::new(10., 0., 0.),
                orientation: 0.,
            },
            acceptable_range: 0.6,
            stationary: None,
        }
    }

    fn frame(request: VisionRequest, middle: VisionCell) -> LocalVisionFrame {
        let mut cells = [[VisionCell::Clear; VISION_COLUMNS]; VISION_ROWS];
        cells[0][VISION_COLUMNS / 2] = middle;
        LocalVisionFrame {
            surface_anchor_z: Some(request.context.origin.point.z),
            physical_anchor_z: Some(request.context.origin.point.z),
            origin_support: wow_navigation::detour::VisionOriginSupport::VerifiedContact,
            origin: request.context.origin,
            facing: request.context.facing,
            sampled_at: request.requested_at,
            assets: None,
            cells,
            ground_heights: [[Some(0.); VISION_COLUMNS]; VISION_ROWS],
            mesh_heights: [[Some(0.); VISION_COLUMNS]; VISION_ROWS],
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
    fn independent_pending_survives_only_compatible_revision_with_source_proof() {
        let now = Instant::now();
        let original = VisionContext {
            independent: true,
            ..context(now)
        };
        let seam = VisionContext {
            owner: VisionOwner {
                route_revision: Some(2),
                ..original.owner
            },
            ..original
        };
        let mut same = LocalVisionHistory::default();
        let r = same.begin_sample(original, now).unwrap();
        assert!(same.record(r, original, now, Some(frame(r, VisionCell::Clear))));
        assert!(
            same.latest_fresh(original, now).is_none(),
            "missing source cannot feed independent same revision"
        );
        assert_eq!(
            same.sample_status(original, now).0,
            VisionSampleStatus::AssetMissing
        );
        assert!(!same_survey_context(
            original,
            VisionContext {
                origin: WorldPosition {
                    point: Vec3::new(0., 0., 1.),
                    ..original.origin
                },
                ..original
            }
        ));
        let mut history = LocalVisionHistory::default();
        let request = history.begin_sample(original, now).unwrap();
        history.retain_independent();
        assert!(history.refresh_context(seam, now));
        assert!(
            history.pending.is_some(),
            "compatible independent job remains admitted"
        );
        assert!(history.record(request, seam, now, Some(frame(request, VisionCell::Clear))));
        assert!(
            history.latest_fresh(seam, now).is_none(),
            "no actual asset proof across revisions"
        );
        for changed in [
            VisionContext {
                goal: Vec3::new(11., 0., 0.),
                ..seam
            },
            VisionContext {
                origin: WorldPosition {
                    map: 2,
                    ..seam.origin
                },
                ..seam
            },
            VisionContext {
                origin: WorldPosition {
                    point: Vec3::new(0., 0., 1.),
                    ..seam.origin
                },
                owner: VisionOwner {
                    route_revision: Some(3),
                    ..seam.owner
                },
                ..seam
            },
            VisionContext { facing: 1., ..seam },
            VisionContext {
                owner: VisionOwner {
                    ownership: OwnershipGeneration(5),
                    ..seam.owner
                },
                ..seam
            },
        ] {
            let mut h = LocalVisionHistory::default();
            let r = h.begin_sample(seam, now).unwrap();
            assert!(!h.record(r, changed, now, Some(frame(r, VisionCell::Clear))));
            assert!(h.latest().is_none());
        }
        let mut history = LocalVisionHistory::default();
        let request = history.begin_sample(original, now).unwrap();
        history.clear();
        assert!(!history.record(request, seam, now, Some(frame(request, VisionCell::Clear))));
        let late = now + MAX_AGE + Duration::from_millis(1);
        let mut history = LocalVisionHistory::default();
        let request = history.begin_sample(original, now).unwrap();
        assert!(history.record(
            request,
            VisionContext {
                position_observed_at: late,
                ..seam
            },
            late,
            Some(frame(request, VisionCell::Clear))
        ));
        assert!(
            history.latest_fresh(seam, late).is_none(),
            "no independent source proof"
        );
    }

    #[test]
    #[ignore = "deployed MMAP and VMAP assets"]
    fn independent_real_asset_fan_survives_healthy_seam_and_not_route_repair() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").expect("assets"));
        let temp = std::env::temp_dir().join(format!("wow-vision-seam-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        let copied_tile = temp.join("0004832.mmtile");
        std::fs::copy(root.join("mmaps/0004832.mmtile"), &copied_tile).unwrap();
        let c = MovementController::new_with_mmaps_and_vmaps(
            wow_navigation::TerrainSampler::new(root.join("maps")).unwrap(),
            &temp,
            root.join("vmaps"),
        )
        .unwrap();
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(-8908.877, -133.39398, 80.49638),
            orientation: 0.,
        };
        let now = Instant::now();
        let original = VisionContext {
            origin,
            independent: true,
            goal: Vec3::new(-8947.64, -132.319, 83.7199),
            ..context(now)
        };
        let mut h = LocalVisionHistory::default();
        let request = h.begin_sample(original, now).unwrap();
        let (frame, assets) = c
            .sample_independent_local_vision(origin, original.facing)
            .expect("actual fan");
        assert!(
            assets.as_ref().is_some_and(VisionAssetEvidence::current),
            "captured source proof"
        );
        let seam = VisionContext {
            owner: VisionOwner {
                route_revision: Some(2),
                ..original.owner
            },
            ..original
        };
        h.retain_independent();
        let done = Instant::now();
        assert!(h.record_scan(
            request,
            seam,
            done,
            VisionScan {
                frame: Some(frame),
                assets,
                ..Default::default()
            }
        ));
        assert!(h.latest_fresh(seam, done).is_some());
        let third = VisionContext {
            owner: VisionOwner {
                route_revision: Some(3),
                ..seam.owner
            },
            ..seam
        };
        h.retain_independent();
        assert!(h.refresh_context(third, done));
        assert!(h.latest_fresh(third, done).is_some());
        assert!(
            !h.should_replan_exact_obstruction(third, done, now),
            "prior route scan cannot actuate repair"
        );
        // Use the copied real mesh evidence with a controlled obstruction.
        let mut blocked = h.latest().unwrap().clone();
        blocked.cells[0][VISION_COLUMNS / 2] = VisionCell::Blocked;
        let assets = h.frames.back().unwrap().assets.as_ref().unwrap().clone();
        h.static_blocks
            .record(&blocked, original.semantic_destination.point, &assets);
        assert!(!h.static_blocks.segments.is_empty());
        let east = Vec3::new(origin.point.x + 1., origin.point.y, origin.point.z);
        let west = Vec3::new(origin.point.x - 1., origin.point.y, origin.point.z);
        let mut choices = vec![east, west];
        h.static_blocks.filter(origin, &mut choices, |p| *p);
        assert_eq!(choices, vec![west]);
        let mut other = h.static_blocks.clone();
        other.select_objective(origin.map, Vec3::default());
        assert!(other.segments.is_empty());
        other = h.static_blocks.clone();
        other.select_objective(1, original.semantic_destination.point);
        assert!(other.segments.is_empty());
        h.static_blocks
            .select_objective(origin.map, original.semantic_destination.point);
        assert!(!h.static_blocks.segments.is_empty());
        // Change only the copied source after the third revision was admitted.
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&copied_tile)
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        assert!(h.latest_fresh(third, done).is_none());
        let mut choices = vec![east, west];
        h.static_blocks.filter(origin, &mut choices, |p| *p);
        assert_eq!(choices, vec![east, west]);
        h.static_blocks
            .record(&blocked, original.semantic_destination.point, &assets);
        assert!(h.static_blocks.segments.is_empty());
        assert_eq!(
            h.sample_status(third, done).0,
            VisionSampleStatus::AssetChanged
        );
        h.clear();
        assert!(h.latest_fresh(third, done).is_none());
        std::fs::remove_file(copied_tile).unwrap();
        std::fs::remove_dir(temp).unwrap();
    }

    #[test]
    fn diagnostic_status_retains_unchanged_evidence_without_time_expiry() {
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
            VisionSampleStatus::Available
        );
    }

    #[test]
    fn exact_collision_requires_verified_opening() {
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
    }

    #[test]
    fn short_obstruction_admission_requires_fresh_supported_origin() {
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
        assert!(history.should_replan_short_obstruction(
            pose,
            next + MAX_AGE + Duration::from_millis(1),
            now
        ));
    }

    #[test]
    fn structural_departure_admission_is_bounded_by_fresh_context() {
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
        assert!(history.should_replan_structural_departure(
            pose,
            now + MAX_AGE + Duration::from_millis(1),
            now
        ));
    }

    #[test]
    fn first_survey_admission_ends_on_invalid_scope_failure_or_sensor_deadline() {
        let start = Instant::now();
        let pose = context(start);
        let mut history = LocalVisionHistory::default();
        assert!(!history.initial_sample_pending(pose, start));
        let request = history.begin_sample(pose, start).unwrap();
        assert!(history.initial_sample_pending(pose, start));
        assert!(history.initial_sample_pending(pose, start + SAMPLE_INTERVAL / 2));
        assert!(!history.initial_sample_pending(pose, start + SAMPLE_INTERVAL));
        assert!(
            history
                .latest_fresh(pose, start + SAMPLE_INTERVAL)
                .is_none()
        );
        let mut other = pose;
        other.origin.map = 2;
        assert!(!history.initial_sample_pending(other, start));
        assert!(history.record(request, pose, start, None));
        assert!(!history.initial_sample_pending(pose, start));
        history.begin_sample(pose, start + SAMPLE_INTERVAL).unwrap();
        assert!(!history.initial_sample_pending(pose, start + SAMPLE_INTERVAL));
    }

    #[test]
    fn first_survey_releases_exact_frame_but_not_one_from_a_previous_pose() {
        let start = Instant::now();
        let pose = context(start);
        let mut history = LocalVisionHistory::default();
        let request = history.begin_sample(pose, start).unwrap();
        assert!(history.initial_sample_pending(pose, start));
        let mut moved = pose;
        moved.origin.point.y += 0.01;
        assert!(!history.initial_sample_pending(moved, start));
        let complete = start + SAMPLE_INTERVAL / 2;
        assert!(history.record(
            request,
            pose,
            complete,
            Some(frame(request, VisionCell::Blocked))
        ));
        assert!(!history.initial_sample_pending(pose, complete));
        assert!(history.latest_fresh(pose, complete).is_some());
        assert!(history.latest_fresh(moved, complete).is_none());
    }

    #[test]
    fn changed_exact_scope_replaces_invalidated_scan_before_next_sensor_cadence() {
        let start = Instant::now();
        let original = VisionContext {
            independent: true,
            ..context(start)
        };
        let settled = start + Duration::from_millis(98);
        // These are the actual invalidation classes from paced Coldridge and
        // Abbey routes. A new exact sample is due, even within the old scope's
        // periodic sampling interval. No obsolete frame may be reused.
        for (changed, reason) in [
            (
                VisionContext {
                    stationary: Some(StationaryVisionKey {
                        stop_started: start,
                        stop_client_time: 100,
                        settled_client_time: 101,
                    }),
                    position_observed_at: settled,
                    ..original
                },
                "pose_basis_or_survey_scope_changed",
            ),
            (
                VisionContext {
                    origin: WorldPosition {
                        point: Vec3::new(0.01, 0., 0.),
                        ..original.origin
                    },
                    position_observed_at: settled,
                    ..original
                },
                "origin_shift",
            ),
            (
                VisionContext {
                    origin: WorldPosition {
                        point: Vec3::new(0., 0., -0.5),
                        ..original.origin
                    },
                    position_observed_at: settled,
                    ..original
                },
                "floor_changed",
            ),
        ] {
            let mut h = LocalVisionHistory::default();
            let old = h.begin_sample(original, start).unwrap();
            assert!(h.initial_sample_pending(original, start));
            // Same order as update(): refresh before draining the finished job.
            assert!(h.refresh_context(changed, settled));
            assert_eq!(h.last_invalidation, Some(reason));
            assert!(!h.record(old, changed, settled, Some(frame(old, VisionCell::Clear))));
            assert_eq!(h.last_scan_outcome.unwrap().1, "request_invalidated");
            assert!(h.latest_fresh(changed, settled).is_none());
            let replacement = h
                .begin_sample(changed, settled)
                .expect("replacement in new scope");
            assert_ne!(old.sequence, replacement.sequence);
            assert!(
                h.initial_sample_pending(changed, settled),
                "ordinary route admission sees the actual pending exact scan"
            );
            assert!(
                h.begin_sample(changed, settled).is_none(),
                "no duplicate request"
            );
            let done = settled + Duration::from_millis(1);
            assert!(h.record(replacement, changed, done, None));
            assert!(
                !h.initial_sample_pending(changed, done),
                "explicit failure permits checked fallback"
            );
            assert!(
                h.begin_sample(changed, done).is_none(),
                "same scope still observes sensor cadence"
            );
        }
    }

    #[tokio::test]
    async fn obsolete_worker_drains_before_replacement_survey_is_admitted() {
        let start = Instant::now() - Duration::from_millis(98);
        let original = context(start);
        let directory = std::env::temp_dir();
        let controller = MovementController::new_with_mmaps(
            wow_navigation::TerrainSampler::new(&directory).unwrap(),
            &directory,
        )
        .unwrap();
        let mut h = LocalVisionHistory::default();
        let release = h.hold_test_sample(original, start);
        let sequence = h.pending.unwrap().sequence;
        let moved = VisionContext {
            origin: WorldPosition {
                point: Vec3::new(0.01, 0., 0.),
                ..original.origin
            },
            position_observed_at: Instant::now(),
            ..original
        };
        h.update(&controller, moved, EnvironmentRequest::default())
            .await;
        assert_eq!(
            h.sample_status(moved, Instant::now()).0,
            VisionSampleStatus::InvalidatedSample
        );
        assert_eq!(h.job.as_ref().unwrap().request.sequence, sequence);
        assert!(!h.initial_sample_pending(moved, Instant::now()));
        release.send(()).unwrap();
        while !h.test_sample_finished() {
            tokio::task::yield_now().await;
        }
        h.update(&controller, moved, EnvironmentRequest::default())
            .await;
        assert_eq!(h.last_scan_outcome.unwrap().1, "request_invalidated");
        assert_eq!(
            h.sample_status(moved, Instant::now()).0,
            VisionSampleStatus::Pending
        );
        assert!(h.initial_sample_pending(moved, Instant::now()));
        assert!(h.latest_fresh(moved, Instant::now()).is_none());
        assert_ne!(h.job.as_ref().unwrap().request.sequence, sequence);
    }

    #[tokio::test]
    async fn one_current_turn_sample_does_not_retry_a_completed_unknown() {
        let start = Instant::now() - SAMPLE_INTERVAL * 2;
        let original = context(start);
        let directory = std::env::temp_dir();
        let controller = MovementController::new_with_mmaps(
            wow_navigation::TerrainSampler::new(&directory).unwrap(),
            &directory,
        )
        .unwrap();
        let mut history = LocalVisionHistory::default();
        let release = history.hold_test_sample(original, start);
        let sequence = history.pending.unwrap().sequence;
        release.send(()).unwrap();
        while !history.test_sample_finished() {
            tokio::task::yield_now().await;
        }
        history
            .update_once(&controller, original, EnvironmentRequest::default())
            .await;
        assert!(history.job.is_none());
        assert!(history.pending.is_none());
        assert_eq!(history.last_request.unwrap().sequence, sequence);
        assert!(!history.initial_sample_pending(original, Instant::now()));
        history
            .update_once(&controller, original, EnvironmentRequest::default())
            .await;
        assert!(history.job.is_none());
        assert_eq!(history.last_request.unwrap().sequence, sequence);
        let changed = VisionContext {
            facing: original.facing + 1.,
            ..original
        };
        history
            .update_once(&controller, changed, EnvironmentRequest::default())
            .await;
        assert_ne!(history.last_request.unwrap().sequence, sequence);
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
    fn supplemental_scan_shares_slot_until_cancelled_worker_releases_lease() {
        let history = LocalVisionHistory::default();
        let ordinary = history.try_scan_slot().unwrap();
        assert!(history.try_scan_slot().is_none());
        let still_running = Arc::clone(&ordinary);
        drop(ordinary);
        assert!(history.try_scan_slot().is_none());
        drop(still_running);
        let supplement = history.try_scan_slot().unwrap();
        assert!(history.try_scan_slot().is_none());
        drop(supplement);
        assert!(history.try_scan_slot().is_some());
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
                VisionRouteState::Failed,
                start + Duration::from_millis(1)
            ),
            "actual progress after first scan invalidates the streak"
        );
        assert!(history.should_replan(pose, now, VisionRouteState::Failed, start));
        assert!(history.latest().unwrap().verified_center_blocked());
    }

    #[test]
    fn cached_obstruction_streak_does_not_follow_a_changed_heading() {
        let start = Instant::now();
        let pose = context(start);
        let mut history = LocalVisionHistory::default();
        sample(&mut history, pose, start, Some(VisionCell::Blocked));
        let now = start + SAMPLE_INTERVAL;
        sample(&mut history, pose, now, Some(VisionCell::Blocked));
        assert!(history.should_replan(pose, now, VisionRouteState::Failed, start));
        let turned = VisionContext {
            facing: 20_f32.to_radians(),
            ..pose
        };
        // Frame reuse is permitted, but the old center ray is not a
        // blockage at the current heading.
        assert!(history.latest_fresh(turned, now).is_some());
        assert!(!history.should_replan(turned, now, VisionRouteState::Failed, start));
        let unsupported = VisionContext {
            facing: 40_f32.to_radians(),
            ..pose
        };
        assert!(history.latest_fresh(unsupported, now).is_none());
        assert!(!history.should_replan(unsupported, now, VisionRouteState::Failed, start));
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
    fn late_request_still_requires_matching_pose_and_owner_evidence() {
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
        assert!(history.record(request, delayed_pose, delayed_now, Some(delayed)));
        assert!(history.latest().is_some());
        let next = history.begin_sample(delayed_pose, delayed_now).unwrap();
        assert!(history.record(next, delayed_pose, delayed_now, None));
        assert!(!history.should_replan(delayed_pose, delayed_now, VisionRouteState::Failed, start));
    }

    #[test]
    fn fresh_frames_are_immediately_eligible_after_route_replacement() {
        let start = Instant::now();
        let mut history = LocalVisionHistory::default();
        let pose = context(start);
        sample(&mut history, pose, start, Some(VisionCell::Blocked));
        let repaired_at = start + SAMPLE_INTERVAL;
        sample(&mut history, pose, repaired_at, Some(VisionCell::Blocked));
        assert!(history.should_replan(pose, repaired_at, VisionRouteState::Failed, start));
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
        assert!(history.should_replan(
            route_changed,
            repaired_at + SAMPLE_INTERVAL * 2,
            VisionRouteState::Failed,
            start
        ));
    }
    #[test]
    fn giver_environment_history_is_exact_to_target_work_world_owner_and_age() {
        let now = Instant::now();
        let pose = VisionContext {
            stationary: Some(StationaryVisionKey {
                stop_started: now,
                stop_client_time: 1,
                settled_client_time: 2,
            }),
            ..context(now)
        };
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
                assets: None,
                frame: None,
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
                .is_some()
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
            stationary: Some(StationaryVisionKey {
                stop_started: now,
                stop_client_time: 1,
                settled_client_time: 2,
            }),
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
                assets: None,
                frame: None,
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

    #[test]
    fn static_block_matches_vertical_profile_at_observed_interval() {
        let block = StaticBlock {
            start: Vec3::new(2., 0., 10.),
            end: Vec3::new(3., 0., 10.),
            heading: 0.,
        };
        let origin = Vec3::new(0., 0., 10.);
        assert!(block.blocks(origin, Vec3::new(4., 0., 10.)));
        for dz in [-2., 2.] {
            assert!(!block.blocks(origin, Vec3::new(4., 0., 10. + dz)));
            // A distant endpoint at a different height alone does not
            // disprove a blocked interval still crossed at its original height.
            assert!(block.blocks(origin, Vec3::new(20., 0., 10. + dz)));
        }
        assert!(!block.blocks(Vec3::new(0., 0., 14.), Vec3::new(4., 0., 14.)));
    }

    #[test]
    fn static_block_memory_persists_in_world_space_and_clears_on_contradiction() {
        use wow_navigation::vmap::StaticClearance;
        let now = Instant::now();
        let ctx = context(now);
        let mut history = LocalVisionHistory::default();
        let request = history.begin_sample(ctx, now).unwrap();
        let mut scan = frame(request, VisionCell::Clear);
        let center = VISION_COLUMNS / 2;
        let east = Vec3::new(4., 0., 0.);
        let north = Vec3::new(0., 4., 0.);
        for row in &mut scan.static_clearance {
            row.fill(StaticClearance::Clear);
        }
        // The adjacent rays are clear. Only the 2..3 yard segment is blocked.
        scan.static_clearance[5][center] = StaticClearance::Blocked;
        history.static_blocks.observe(&scan);
        history.discard_frames();
        let memory = &mut history.static_blocks;
        assert_eq!(memory.segments.len(), 1);
        let short = Vec3::new(1., 0., 0.);
        let mut choices = vec![east, north, short];
        memory.retain_candidates(Vec3::new(0.5, 0., 0.), &mut choices, |p| *p);
        assert_eq!(choices, vec![north, short]);
        // A parallel path and another floor are separate approaches.
        for origin in [Vec3::new(0., 1., 0.), Vec3::new(0., 0., 2.)] {
            let mut choices = vec![Vec3::new(4., origin.y, origin.z), north];
            memory.retain_candidates(origin, &mut choices, |p| *p);
            assert_eq!(choices.len(), 2);
        }
        scan.facing = std::f32::consts::FRAC_PI_2;
        scan.static_clearance[5][center] = StaticClearance::Clear;
        scan.static_clearance[5][0] = StaticClearance::Unknown;
        memory.observe(&scan);
        assert_eq!(
            memory.segments.len(),
            1,
            "partial clear ray cannot erase the block"
        );
        scan.static_clearance[5][0] = StaticClearance::Clear;
        memory.observe(&scan);
        assert!(memory.segments.is_empty());
    }

    #[test]
    fn static_block_memory_uses_measured_profile_and_skips_unknown_endpoints() {
        use wow_navigation::vmap::StaticClearance;
        let now = Instant::now();
        let mut history = LocalVisionHistory::default();
        let request = history.begin_sample(context(now), now).unwrap();
        let mut scan = frame(request, VisionCell::Clear);
        let col = VISION_COLUMNS / 2;
        for row in &mut scan.static_clearance {
            row.fill(StaticClearance::Clear);
        }
        for (row, r) in wow_navigation::detour::VISION_NEAR_RADII
            .into_iter()
            .enumerate()
        {
            scan.ground_heights[row][col] = Some(r * 0.8);
        }
        scan.static_clearance[5][col] = StaticClearance::Blocked;
        let mut memory = StaticBlocks::default();
        memory.observe(&scan);
        let block = *memory.segments.front().unwrap();
        assert_eq!(block.start, Vec3::new(2., 0., 1.6));
        assert_eq!(block.end, Vec3::new(3., 0., 2.4));
        assert!(block.blocks(scan.origin.point, Vec3::new(4., 0., 3.2)));
        assert!(!block.blocks(scan.origin.point, Vec3::new(4., 0., 0.)));
        let mut clear = scan.clone();
        clear.static_clearance[5][col] = StaticClearance::Clear;
        for row in &mut clear.ground_heights {
            row[col] = Some(0.);
        }
        memory.observe(&clear);
        assert_eq!(
            memory.segments.len(),
            1,
            "a different floor is not a contradiction"
        );
        scan.static_clearance[5][col] = StaticClearance::Clear;
        memory.observe(&scan);
        assert!(
            memory.segments.is_empty(),
            "matching clear physical profile supersedes obstruction"
        );
        scan.cells[5][col] = VisionCell::UnsafeDrop;
        scan.ground_heights[5][col] = None;
        memory.observe(&scan);
        assert!(
            memory.segments.is_empty(),
            "an unwitnessed mesh jump must not poison memory"
        );
    }

    #[test]
    fn static_block_memory_ignores_unknown_and_rechecks_only_oldest_matching_choice() {
        let now = Instant::now();
        let mut h = LocalVisionHistory::default();
        let req = h.begin_sample(context(now), now).unwrap();
        let mut memory = StaticBlocks::default();
        for cell in [VisionCell::Unknown, VisionCell::Occluded, VisionCell::Clear] {
            memory.observe(&frame(req, cell));
        }
        assert!(memory.segments.is_empty());
        let east = Vec3::new(4., 0., 0.);
        let north = Vec3::new(0., 4., 0.);
        let blocked = frame(req, VisionCell::Blocked);
        let mut lip = frame(req, VisionCell::UnsafeDrop);
        lip.facing = std::f32::consts::FRAC_PI_2;
        // A frame without asset proof remains usable for its original
        // advisory purpose, but cannot seed persistent obstruction history.
        assert!(h.record(req, context(now), now, Some(blocked.clone())));
        assert!(h.static_blocks.segments.is_empty());
        memory.observe(&blocked);
        memory.observe(&lip);
        let mut choices = vec![north, east];
        memory.retain_candidates(Vec3::default(), &mut choices, |p| *p);
        assert_eq!(choices, vec![east]);
        memory.observe(&blocked);
        assert_eq!(memory.segments.len(), 2);
        let mut choices = vec![east, north];
        memory.retain_candidates(Vec3::default(), &mut choices, |p| *p);
        assert_eq!(choices, vec![north]);
        let mut scan = blocked;
        for n in 1..=STATIC_BLOCK_MEMORY_CAPACITY {
            scan.origin.point.x = n as f32;
            memory.observe(&scan);
        }
        assert_eq!(memory.segments.len(), STATIC_BLOCK_MEMORY_CAPACITY);
        assert_eq!(memory.segments.front().unwrap().start.x, 1.);
    }
}
