use super::*;
use serde_json::{Value, json};
use wow_policy::combat::survival::{Encounter, assess, escape_route_is_safe, ring};
use wow_policy::risk::ground_effects::{
    GroundEffectRisk, GroundEffectSource, GroundEffects, observed_hostile_ground_effects,
};

const ESCAPE_FAILURE_TTL: Duration = Duration::from_secs(15);
// The policy generates at most three 16-direction rings per attempt.
const MAX_ESCAPE_FAILURES: usize = 48;
const ESCAPE_FAILURE_RADIUS: f32 = 4.;

#[derive(Default)]
struct EscapeFailures(Vec<(WorldPosition, Instant)>);

impl EscapeFailures {
    fn blocked(&self, destination: WorldPosition, now: Instant) -> bool {
        self.0
            .iter()
            .any(|(failed, until)| now < *until && nearby_escape_exit(*failed, destination))
    }

    fn record(&mut self, destination: WorldPosition, now: Instant) {
        if !destination.point.is_finite() {
            return;
        }
        self.0.retain(|(old, until)| {
            now < *until && !(old.map == destination.map && old.point == destination.point)
        });
        if self.0.len() >= MAX_ESCAPE_FAILURES {
            self.0.remove(0);
        }
        self.0.push((destination, now + ESCAPE_FAILURE_TTL));
    }
}

fn nearby_escape_exit(a: WorldPosition, b: WorldPosition) -> bool {
    a.map == b.map
        && (a.point.x - b.point.x).hypot(a.point.y - b.point.y) <= ESCAPE_FAILURE_RADIUS
        && (a.point.z - b.point.z).abs() <= 5.
}

/// Reuse the encounter's bounded direction-rings and shared hazard/hostile
/// clearance. These are planner candidates, never a path or a movement step.
fn environmental_escape_candidates(
    start: WorldPosition,
    effects: &GroundEffects,
    combat_danger: &[Vec3],
) -> Vec<Vec3> {
    // The same three bounded rings also cover an observed large-radius
    // effect. Extend the search only by the minimum distance to the edge of
    // the areas touching the player; the shared route checks still reject
    // every unverified direction and endpoint.
    let nearest_exit = effects
        .areas
        .iter()
        .filter(|area| area.center.map == start.map)
        .map(|area| (area.radius_yards - area.center.point.distance(start.point)).max(0.))
        .fold(0.0_f32, f32::max);
    let offset = (nearest_exit + 2. - 8.).max(0.);
    [8., 16., 32.]
        .into_iter()
        .flat_map(|radius| ring(start.point, radius + offset))
        .filter(|&point| {
            effects.route_exits_danger(start, &[point])
                && escape_route_is_safe(start.point, &[point], combat_danger)
        })
        .collect()
}

// Bounded advisory avoidance evidence. Durable import retains its original expiry.
use wow_infra::memory::durable::{
    DEATH_RISK_FLOOR_YARDS, DEATH_RISK_TTL, DeathRiskRecord, MAX_DEATH_RISKS,
    death_risk_area_matches, wall_time_ms,
};

struct DeathRisk {
    entry: u32,
    position: WorldPosition,
    expires: Instant,
}

impl DeathRisk {
    fn matches(&self, entry: u32, position: WorldPosition) -> bool {
        death_risk_area_matches(self.entry, self.position, entry, position)
    }
}

fn confirmed_death_risk_owner(state: &wow_state::AuthoritativeState) -> Option<EntityId> {
    state
        .session
        .character_guid
        .filter(|id| state.session.in_world && *id != 0)
        .map(EntityId)
}

#[derive(Default)]
struct DeathRisks {
    owner: Option<EntityId>,
    recent: Vec<DeathRisk>,
}

impl DeathRisks {
    fn record(&mut self, owner: EntityId, entry: u32, position: WorldPosition, now: Instant) {
        self.record_with_expiry(owner, entry, position, now, now + DEATH_RISK_TTL);
    }
    fn record_with_expiry(
        &mut self,
        owner: EntityId,
        entry: u32,
        position: WorldPosition,
        now: Instant,
        expires: Instant,
    ) {
        if entry == 0 || !position.point.is_finite() || expires <= now {
            return;
        }
        if self.owner != Some(owner) {
            self.recent.clear();
            self.owner = Some(owner);
        }
        self.recent.retain(|risk| now < risk.expires);
        let position = if let Some(index) = self
            .recent
            .iter()
            .position(|risk| risk.matches(entry, position))
        {
            // Preserve existing anchor and newer local evidence on reload.
            if self.recent[index].expires >= expires {
                return;
            }
            self.recent.remove(index).position
        } else {
            position
        };
        if self.recent.len() >= MAX_DEATH_RISKS {
            let oldest = self
                .recent
                .iter()
                .enumerate()
                .min_by_key(|(_, risk)| risk.expires)
                .map(|(index, risk)| (index, risk.expires));
            if let Some((index, first_expiry)) = oldest {
                if first_expiry > expires {
                    return;
                }
                self.recent.remove(index);
            }
        }
        self.recent.push(DeathRisk {
            entry,
            position,
            expires,
        });
    }

    fn matches(
        &self,
        owner: Option<EntityId>,
        entry: u32,
        position: Option<WorldPosition>,
        now: Instant,
    ) -> bool {
        owner.is_some()
            && self.owner == owner
            && position.is_some_and(|position| {
                self.recent
                    .iter()
                    .any(|risk| now < risk.expires && risk.matches(entry, position))
            })
    }
}

const TACTICAL_REPOSITION_BUDGET: Duration = Duration::from_secs(2);
const TACTICAL_ENCOUNTER_QUIET: Duration = Duration::from_secs(5);

#[derive(Default)]
struct CasterEngagement {
    tried: bool,
    quiet_since: Option<Instant>,
    active: Option<(EntityId, u32, Instant)>,
}

impl CasterEngagement {
    fn observe(&mut self, engaged: bool, now: Instant) {
        if engaged {
            if self.quiet_since.take().is_some_and(|since| {
                now.saturating_duration_since(since) >= TACTICAL_ENCOUNTER_QUIET
            }) {
                self.tried = false;
            }
        } else {
            self.quiet_since.get_or_insert(now);
        }
    }

    fn begin(&mut self, target: EntityId, spell: u32, now: Instant) {
        self.tried = true;
        self.active = Some((target, spell, now + TACTICAL_REPOSITION_BUDGET));
    }
}

#[derive(Default)]
struct EscapePetRecall {
    attempted: bool,
    first_step: Option<(MovementId, WorldPosition, StateRevision)>,
}

#[derive(Default)]
struct EnvironmentalEscape {
    // Keep only exact previously exposed sources. An unrelated uncertain
    // replacement cannot inherit a confirmed environmental episode.
    sources: Vec<GroundEffectSource>,
    movement: Option<MovementId>,
}

impl EnvironmentalEscape {
    fn confirmed(&self) -> bool {
        !self.sources.is_empty()
    }

    fn observe(&mut self, effects: &GroundEffects, position: Option<WorldPosition>) {
        self.sources.retain(|&source| {
            position.map_or_else(
                || effects.contains_source(source),
                |position| {
                    effects.source_position_risk(source, position)
                        != GroundEffectRisk::ClearOfObserved
                },
            )
        });
        if let Some(position) = position {
            for source in effects
                .confirmed_exposures(position)
                .map(|area| area.source())
            {
                if !self.sources.contains(&source) {
                    self.sources.push(source);
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Safety {
    pub(super) encounter: Encounter,
    pub(super) corpse_target: Option<WorldPosition>,
    corpse_approach_failure: Option<(
        CorpseApproachFailure,
        wow_navigation::GroundObstructionWitness,
    )>,
    release: Retry,
    death_requests: BTreeMap<ActionId, DeathRequestEvidence>,
    self_resurrection_until: Option<Instant>,
    query: Retry,
    route: Retry,
    reclaim_stage: usize,
    reclaim_after: Option<Instant>,
    ghost_since: Option<Instant>,
    protection: Option<Instant>,
    escape_retry: Option<Instant>,
    escape_failures: EscapeFailures,
    escape_pet_recall: EscapePetRecall,
    environmental_escape: EnvironmentalEscape,
    death_risks: DeathRisks,
    caster_engagement: CasterEngagement,
    mode: &'static str,
    last_assessed: Option<Instant>,
    last_event: Option<(&'static str, Option<EntityId>, usize, usize)>,
}

#[derive(Clone, Copy)]
struct CorpseApproachFailure {
    context: wow_navigation::GroundPreviewContext,
    generation: u64,
    corpse: WorldPosition,
    origin: WorldPosition,
    destination: WorldPosition,
    expires: Instant,
}

impl CorpseApproachFailure {
    fn matches(
        self,
        context: wow_navigation::GroundPreviewContext,
        generation: u64,
        corpse: WorldPosition,
        origin: WorldPosition,
        now: Instant,
    ) -> bool {
        self.context.character == context.character
            && ValidityStamp {
                state: context.stamp.state,
                ..self.context.stamp
            } == context.stamp
            && self.generation == generation
            && self.corpse == corpse
            && self.origin == origin
            && now < self.expires
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DeathRequestKind {
    Release,
    Query,
}

#[derive(Clone, Copy)]
struct DeathRequestEvidence {
    kind: DeathRequestKind,
    generation: u64,
    context: EconomicReceiptContext,
}

#[derive(Default)]
struct Retry {
    attempts: usize,
    next: Option<Instant>,
}
impl Retry {
    fn reserve_due(&mut self, now: Instant, seconds: &[u64]) -> bool {
        if self.next.is_some_and(|deadline| now < deadline) {
            return false;
        }
        let Some(&delay) = seconds.get(self.attempts) else {
            return false;
        };
        self.next = Some(now + Duration::from_secs(delay));
        true
    }

    fn record_sent(&mut self) {
        self.attempts += 1;
    }

    fn due(&mut self, now: Instant, seconds: &[u64]) -> bool {
        if !self.reserve_due(now, seconds) {
            return false;
        }
        self.record_sent();
        true
    }
}

impl MovementPurpose {
    pub(super) fn recovery(self) -> bool {
        matches!(
            self,
            Self::SurvivalApproach | Self::CorpseRun | Self::Escape | Self::TacticalReposition
        )
    }
    pub(super) fn checks_combat_route_risk(self) -> bool {
        matches!(self, Self::Escape | Self::TacticalReposition)
    }
}

impl Safety {
    pub(super) fn reset_session(&mut self) {
        let mut death_risks = std::mem::take(&mut self.death_risks);
        let now = Instant::now();
        death_risks.recent.retain(|risk| now < risk.expires);
        *self = Self {
            death_risks,
            ..Self::default()
        };
    }

    pub(super) fn confirm_reconnect_character(&mut self, character: EntityId) {
        if character == EntityId(0) || self.death_risks.owner != Some(character) {
            self.forget_death_risks();
        }
    }

    pub(super) fn forget_death_risks(&mut self) {
        self.death_risks = Default::default();
    }

    pub(super) fn reconnect_death_risk_count(
        &self,
        state: &wow_state::AuthoritativeState,
        now: Instant,
    ) -> usize {
        let owner = confirmed_death_risk_owner(state);
        if owner.is_none() || self.death_risks.owner != owner {
            return 0;
        }
        self.death_risks
            .recent
            .iter()
            .filter(|risk| now < risk.expires)
            .count()
    }

    pub(super) fn record_death(
        &mut self,
        state: &wow_state::AuthoritativeState,
    ) -> Vec<DeathRiskRecord> {
        let Some((player, at)) = confirmed_death_risk_owner(state).zip(state.position.player)
        else {
            return Vec::new();
        };
        let now = Instant::now();
        let observed_at = wall_time_ms();
        let mut durable = Vec::new();
        for enemy in state.entities.0.values().filter(|enemy| {
            enemy.id != player
                && enemy.kind == wow_state::entities::EntityKind::Unit
                && !enemy.is_dead()
                && enemy.target == Some(player)
        }) {
            if let Some(position) = enemy.position
                && position.map == at.map
                && (position.point.z - at.point.z).abs() <= DEATH_RISK_FLOOR_YARDS
                && Yards::between(at.point, position.point)
                    .is_some_and(|distance| distance.0 <= 40.)
            {
                self.death_risks.record(player, enemy.entry, position, now);
                // Local avoidance may use operational pose; persistence requires
                // actual server pose plus observed hostile targeting evidence.
                if state.position.provenance.is_server()
                    && enemy.hostile
                    && let Some(record) =
                        DeathRiskRecord::observed(enemy.entry, position, observed_at)
                    && durable.len() < MAX_DEATH_RISKS
                {
                    durable.push(record);
                }
            }
        }
        durable
    }

    pub(super) fn restore_death_risks(
        &mut self,
        character: u64,
        records: Vec<DeathRiskRecord>,
        now: Instant,
    ) {
        let wall_now = wall_time_ms();
        for record in records.into_iter().take(MAX_DEATH_RISKS) {
            if record.valid_at(wall_now)
                && let Some(expires) =
                    now.checked_add(Duration::from_millis(record.expires_at_ms - wall_now))
            {
                self.death_risks.record_with_expiry(
                    EntityId(character),
                    record.entry,
                    record.position,
                    now,
                    expires,
                );
            }
        }
    }

    pub(super) fn transition(
        &mut self,
        status: PlayerLifeStatus,
        previous: Option<PlayerLifeStatus>,
    ) {
        let now = Instant::now();
        match status {
            PlayerLifeStatus::Dead | PlayerLifeStatus::Ghost => {
                if !previous.is_some_and(PlayerLifeStatus::requires_recovery) {
                    self.encounter = Encounter::default();
                    self.last_assessed = None;
                    self.escape_failures = EscapeFailures::default();
                    self.escape_pet_recall = EscapePetRecall::default();
                    self.environmental_escape = EnvironmentalEscape::default();
                    self.caster_engagement = CasterEngagement::default();
                    self.release = Retry::default();
                    self.death_requests.clear();
                    self.self_resurrection_until = None;
                    self.query = Retry::default();
                    self.reset_route();
                    self.mode = "death_recovery";
                    self.protection = None;
                }
                if status == PlayerLifeStatus::Ghost {
                    self.ghost_since = Some(now);
                }
            }
            PlayerLifeStatus::Alive
                if previous.is_some_and(PlayerLifeStatus::requires_recovery) =>
            {
                self.protection = Some(now + Duration::from_secs(60));
                self.ghost_since = None;
                self.mode = "recover";
                self.reset_route();
            }
            _ => {}
        }
    }
    pub(super) fn reset_route(&mut self) {
        self.corpse_target = None;
        self.corpse_approach_failure = None;
        self.route = Retry::default();
        self.reclaim_stage = 0;
        self.reclaim_after = None;
    }
    fn reclaim_radius(&self) -> f32 {
        [32., 18., 10., 5.][self.reclaim_stage]
    }
    pub(super) fn retry_closer(&mut self, now: Instant) -> bool {
        if self.reclaim_radius() <= 5. {
            return false;
        }
        self.reclaim_stage += 1;
        self.reclaim_after = Some(now + Duration::from_secs(10));
        self.route = Retry::default();
        true
    }
    pub(super) fn reclaim_waiting(&self, now: Instant) -> bool {
        self.reclaim_after.is_some_and(|t| now < t)
    }
    pub(super) fn self_resurrection_untried(&self) -> bool {
        self.release.attempts == 0 && self.self_resurrection_until.is_none()
    }
    pub(super) fn self_resurrection_waiting(&self, now: Instant) -> bool {
        self.self_resurrection_until
            .is_some_and(|deadline| now < deadline)
    }
    pub(super) fn note_self_resurrection(&mut self, now: Instant) {
        self.self_resurrection_until = Some(now + Duration::from_secs(3));
    }
    pub(super) fn release_due(&mut self, now: Instant) -> bool {
        self.release.reserve_due(now, &[2, 5, 10])
    }
    pub(super) fn query_due(&mut self, now: Instant) -> bool {
        self.query
            .reserve_due(now, &[2, 2, 5, 15, 30, 60, 120, 300])
    }
    pub(super) fn note_death_request_sent(
        &mut self,
        kind: DeathRequestKind,
        action: ActionId,
        state: &LaneState,
    ) {
        let retry = match kind {
            DeathRequestKind::Release => &mut self.release,
            DeathRequestKind::Query => &mut self.query,
        };
        retry.record_sent();
        self.death_requests.insert(
            action,
            DeathRequestEvidence {
                kind,
                generation: state.authoritative.life.recovery_generation,
                context: EconomicReceiptContext::capture(state),
            },
        );
    }

    pub(super) fn death_request_transport_result(
        &mut self,
        action: ActionId,
        accepted: bool,
        state: &LaneState,
        phase: PlayerLifeStatus,
    ) {
        let Some(evidence) = self.death_requests.remove(&action) else {
            return;
        };
        let phase_matches = matches!(
            (evidence.kind, phase),
            (DeathRequestKind::Release, PlayerLifeStatus::Dead)
                | (DeathRequestKind::Query, PlayerLifeStatus::Ghost)
        );
        if accepted
            || !phase_matches
            || evidence.generation != state.authoritative.life.recovery_generation
            || !evidence.context.matches(state)
        {
            return;
        }
        let retry = match evidence.kind {
            DeathRequestKind::Release => &mut self.release,
            DeathRequestKind::Query => &mut self.query,
        };
        retry.attempts = retry.attempts.saturating_sub(1);
        // The original pacing deadline remains in force after definite rejection.
    }

    pub(super) fn release_exhausted(&self) -> bool {
        self.release.attempts >= 3
    }
    pub(super) fn query_exhausted(&self) -> bool {
        self.query.attempts >= 8
    }

    pub(super) fn settled(&self, now: Instant) -> bool {
        self.ghost_since
            .is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(10))
    }
    pub(super) fn status(&self) -> Value {
        let mut data = json!(self.encounter);
        data["mode"] = json!(self.mode);
        data["environmental_escape"] = json!(self.environmental_escape.confirmed());
        let now = Instant::now();
        data["assessment_age_ms"] = json!(
            self.last_assessed
                .map(|at| now.saturating_duration_since(at).as_millis())
        );
        data["failed_escape_exits"] = json!(
            self.escape_failures
                .0
                .iter()
                .filter(|(_, until)| now < *until)
                .map(|(destination, until)| json!({
                    "destination": destination,
                    "remaining_ms": until.saturating_duration_since(now).as_millis(),
                }))
                .collect::<Vec<_>>()
        );
        data["post_death_ms"] = json!(
            self.protection
                .map(|t| t.saturating_duration_since(Instant::now()).as_millis())
        );
        data
    }
}

impl LaneEngine {
    pub(super) fn try_caster_reposition(
        &mut self,
        snapshot: &Snapshot,
        target: EntityId,
        command: &GameplayCommand,
    ) -> bool {
        let GameplayCommand::Cast {
            spell,
            target: Some(cast_target),
        } = command
        else {
            return false;
        };
        let now = Instant::now();
        if *cast_target != target
            || self.safety.caster_engagement.tried
            || self.pending_movement.is_some()
            || self.pending_facing.is_some()
            || self.pending_dismount.is_some()
            || self.observed_mounted() == Some(true)
            || !self.state.mission.permissions.contains(PermissionSet::MOVE)
            || self
                .movement_controller
                .as_ref()
                .is_none_or(|controller| !controller.has_navigation_data())
        {
            return false;
        }
        let Some(destination) = wow_policy::combat::survival::caster_reposition_destination(
            snapshot,
            &self.safety.encounter,
            command,
        ) else {
            return false;
        };
        self.safety.caster_engagement.begin(target, *spell, now);
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_world_movement(
            destination,
            1.,
            None,
            PlanOrigin::Recovery,
            work,
            MovementPurpose::TacticalReposition,
        );
        self.diagnostic(
            DiagnosticStream::Transition,
            "combat_tactical_reposition",
            json!({"target": target, "destination": destination, "budget_ms": TACTICAL_REPOSITION_BUDGET.as_millis()}),
        );
        true
    }

    fn tactical_still_viable(
        &self,
        snapshot: &Snapshot,
        encounter: &Encounter,
        now: Instant,
    ) -> bool {
        self.safety
            .caster_engagement
            .active
            .is_some_and(|(target, _, deadline)| {
                now < deadline
                    && wow_policy::combat::survival::caster_reposition_context(snapshot, encounter)
                        .is_some_and(|(_, threat)| threat.id == target)
                    && self.pending_movement.as_ref().is_some_and(|movement| {
                        self.tactical_cast_envelope_contains(
                            movement.destination.map,
                            &[movement.destination.point],
                        )
                    })
            })
    }

    /// A target can move while its pet engagement is still valid. Keep the
    /// committed route and each step within the selected cast's live envelope.
    pub(super) fn tactical_cast_envelope_contains(&self, map: u32, points: &[Vec3]) -> bool {
        let Some((target, spell, _)) = self.safety.caster_engagement.active else {
            return false;
        };
        let Some(enemy) = self
            .state
            .authoritative
            .entities
            .0
            .get(&target)
            .and_then(|entity| entity.position)
            .filter(|position| position.map == map && position.point.is_finite())
        else {
            return false;
        };
        let Some((minimum, maximum)) = wow_policy::combat::spells::range_for(spell, true) else {
            return false;
        };
        !points.is_empty()
            && points.iter().all(|point| {
                let distance = point.distance(enemy.point);
                distance >= minimum && distance <= maximum
            })
    }

    pub(super) fn refresh_tactical_reposition(&mut self) -> bool {
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let now = Instant::now();
        let player = confirmed_death_risk_owner(&snapshot.state);
        let encounter = assess(
            &snapshot,
            |entry, at| self.safety.death_risks.matches(player, entry, at, now),
            self.safety
                .protection
                .is_some_and(|deadline| now < deadline),
        );
        if !self.tactical_still_viable(&snapshot, &encounter, now) {
            return false;
        }
        self.safety.encounter.escape_danger = encounter.escape_danger;
        true
    }

    pub(super) async fn maybe_recall_pet_after_escape_step(
        &mut self,
        position: WorldPosition,
    ) -> bool {
        if self.safety.escape_pet_recall.attempted {
            return true;
        }
        let Some(movement) = self
            .pending_movement
            .as_ref()
            .filter(|movement| movement.purpose == MovementPurpose::Escape)
        else {
            return true;
        };
        let id = movement.runtime.id;
        let recorded = self.safety.escape_pet_recall.first_step;
        let Some((earlier_id, start, revision)) = recorded else {
            self.safety.escape_pet_recall.first_step =
                Some((id, position, self.state.authoritative.revision));
            return true;
        };
        if earlier_id != id {
            self.safety.escape_pet_recall.first_step =
                Some((id, position, self.state.authoritative.revision));
            return true;
        }
        // Do not issue pet movement merely because a player move was queued:
        // also require a newer, matching-mover position that progressed.
        if movement
            .progress_revision
            .is_none_or(|actual| actual <= revision)
            || start.map != position.map
            || !Yards::between(start.point, position.point)
                .is_some_and(|distance| distance.0 >= 0.35)
        {
            return true;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let Some(pet) = wow_policy::combat::pets::escape_recall_pet(&snapshot) else {
            return true;
        };
        self.safety.escape_pet_recall.attempted = true;
        let running = self
            .propose_command(GameplayCommand::PetFollow { pet }, false)
            .await;
        if running {
            // Movement accounting belongs to the primary move, not the
            // optional follow that follows it through the same fence.
            self.last_dispatch = DispatchOutcome::Sent;
        }
        running
    }

    /// Completing a real combat escape leg is not a failed route retry.
    /// Release the planning cooldown only for operational progress under
    /// current direct pressure; the normal safety tick still chooses whether
    /// continuing escape is necessary and validates the new route.
    pub(super) fn completed_combat_escape_leg(&mut self, movement: &PendingMovement) -> bool {
        if movement.purpose != MovementPurpose::Escape
            || self.owns_environmental_escape(movement)
            || (movement.lifecycle.projected.is_none() && movement.lifecycle.observed.is_none())
        {
            return false;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if wow_policy::combat::engagement::attackers(&snapshot).is_empty() {
            return false;
        }
        self.safety.escape_retry = None;
        true
    }

    pub(super) fn record_failed_escape_exit(&mut self, destination: WorldPosition) {
        self.safety
            .escape_failures
            .record(destination, Instant::now());
    }

    pub(super) fn death_status(&self) -> Value {
        let life = &self.state.authoritative.life;
        json!({"state":format!("{:?}",self.player_life_status()),"generation":life.recovery_generation,
        "corpse":{"position":life.corpse,"reclaim_ready_ms":life.reclaim_ready_at_ms,"destination":self.pending_movement.as_ref().filter(|m|m.purpose==MovementPurpose::CorpseRun).map(|m|m.destination)},
        "release_attempts":self.safety.release.attempts,"query_attempts":self.safety.query.attempts,
        "route_attempts":self.safety.route.attempts,"reclaim_attempts":self.corpse_reclaim_attempts,"reclaim_radius":self.safety.reclaim_radius()})
    }

    fn safety_route(
        &mut self,
        purpose: MovementPurpose,
        destinations: Vec<Vec3>,
        acceptable_range: f32,
    ) -> bool {
        self.refresh_owned_stop();
        if self.pending_owned_stop.is_some() {
            return false;
        }
        let Some((&point, others)) = destinations.split_first() else {
            return false;
        };
        let destination = self.local_world_position(point);
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.queue_movement(
            point,
            acceptable_range,
            None,
            PlanOrigin::Recovery,
            work,
            purpose,
        );
        if let Some(m) = self.pending_movement.as_mut() {
            m.alternate_destinations = others.to_vec();
            true
        } else {
            false
        }
    }

    pub(super) fn safe_reclaim_position(
        &self,
        player: EntityId,
        position: WorldPosition,
        corpse: WorldPosition,
    ) -> bool {
        let state = &self.state.authoritative;
        let entities = &state.entities.0;
        let owner = confirmed_death_risk_owner(state).filter(|owner| *owner == player);
        let now = Instant::now();
        position.map == corpse.map
            && position.point.distance(corpse.point) <= self.safety.reclaim_radius()
            && corpse_reclaim_is_safe(entities, player, position)
            && !entities.values().any(|e| {
                !e.is_dead()
                    && (e.target == Some(player)
                        || (e.kind == wow_state::entities::EntityKind::Unit
                            && self
                                .safety
                                .death_risks
                                .matches(owner, e.entry, e.position, now)))
                    && e.position.is_some_and(|p| {
                        p.map == position.map
                            && p.point.distance(position.point) < CORPSE_HOSTILE_CLEARANCE_YARDS
                    })
            })
    }

    pub(super) fn record_failed_corpse_approach(
        &mut self,
        context: wow_navigation::GroundPreviewContext,
        origin: WorldPosition,
        destination: WorldPosition,
        witness: wow_navigation::GroundObstructionWitness,
    ) {
        let Some(corpse) = self.state.authoritative.life.corpse else {
            return;
        };
        let generation = self.state.authoritative.life.recovery_generation;
        let now = Instant::now();
        if self
            .safety
            .corpse_approach_failure
            .is_some_and(|(failed, _)| {
                failed.matches(context, generation, corpse, origin, now)
                    && failed.destination == destination
            })
        {
            return;
        }
        self.safety.corpse_approach_failure = Some((
            CorpseApproachFailure {
                context,
                generation,
                corpse,
                origin,
                destination,
                expires: now + Duration::from_secs(30),
            },
            witness,
        ));
    }

    pub(super) fn route_to_corpse(
        &mut self,
        player: EntityId,
        from: WorldPosition,
        corpse: WorldPosition,
    ) {
        if !self
            .safety
            .route
            .due(Instant::now(), &[15, 30, 60, 120, 300])
        {
            return;
        }
        self.safety.corpse_target = Some(corpse);
        let Some(controller) = self.movement_controller.as_ref() else {
            return;
        };
        let context = wow_navigation::GroundPreviewContext {
            stamp: self.state.stamp(),
            character: player.0,
        };
        let failed = self
            .safety
            .corpse_approach_failure
            .filter(|(failed, witness)| {
                failed.matches(
                    context,
                    self.state.authoritative.life.recovery_generation,
                    corpse,
                    from,
                    Instant::now(),
                ) && controller.revalidate_ground_obstruction(*witness, context, from)
            });
        self.safety.corpse_approach_failure = failed;
        let mut points: Vec<_> = ring(corpse.point, self.safety.reclaim_radius() - 4.)
            .chain(std::iter::once(corpse.point))
            .filter_map(|point| {
                controller
                    .project_grounded_waypoint(WorldPosition { point, ..corpse })
                    .ok()
            })
            .filter(|&p| self.safe_reclaim_position(player, p, corpse))
            .filter(|p| {
                !failed.is_some_and(|(failed, _)| {
                    failed.destination.map == p.map && failed.destination.point == p.point
                })
            })
            .map(|p| p.point)
            .collect();
        points.sort_by(|a, b| from.point.distance(*a).total_cmp(&from.point.distance(*b)));
        self.safety_route(MovementPurpose::CorpseRun, points, 3.);
        self.diagnostic(
            DiagnosticStream::Transition,
            "death_route",
            self.death_status(),
        );
    }

    pub(super) fn owns_environmental_escape(&self, movement: &PendingMovement) -> bool {
        movement.purpose == MovementPurpose::Escape
            && self.safety.environmental_escape.movement == Some(movement.runtime.id)
    }

    /// Ownership, mission, permission and world fences revoke this episode
    /// without a movement command. An unrelated route (including ordinary
    /// combat escape) is never discarded simply because an old tag exists.
    pub(super) fn clear_environmental_escape(&mut self) {
        if let Some(movement) = self
            .pending_movement
            .as_ref()
            .filter(|m| self.owns_environmental_escape(m))
        {
            let id = movement.runtime.id;
            let work = movement.work.id;
            if self
                .route_job
                .as_ref()
                .is_some_and(|job| job.token.movement == id)
            {
                self.cancel_route_job();
            }
            self.pending_movement = None;
            if self
                .current_work
                .as_ref()
                .is_some_and(|current| current.id == work)
            {
                self.current_work = None;
            }
        }
        self.safety.environmental_escape = EnvironmentalEscape::default();
        if self.safety.mode == "environmental_escape" {
            self.safety.mode = "";
            self.safety.encounter = Encounter::default();
            self.safety.last_event = None;
            self.safety.last_assessed = None;
        }
    }

    fn environmental_ground_control(&self, snapshot: &Snapshot) -> bool {
        let state = &snapshot.state;
        let locomotion = wow_navigation::LocomotionMode::from_server_flags(
            state.control.mover.is_some(),
            state.position.flags,
        );
        state.control.mover.is_none()
            && state
                .position
                .player
                .is_some_and(|position| position.point.is_finite())
            && !self.transport_passenger_hold(self.pending_movement.as_ref())
            && locomotion == wow_navigation::LocomotionMode::Ground
            && !locomotion.blocks_ground_steps(state.position.flags)
    }

    async fn relinquish_environmental_movement(
        &mut self,
        ground_control: bool,
        reason: &'static str,
    ) -> bool {
        let mut running = true;
        if ground_control {
            running = self
                .stop_active_movement_for_handoff(reason)
                .await
                .driver_alive();
        } else if self.pending_movement.is_some() {
            // Passenger/airborne/controlled mover observations are not proof
            // that a grounded stop is valid. Cancel only our local route lease.
            self.cancel_route_job();
            self.pending_movement = None;
            self.current_work = None;
        }
        self.safety.environmental_escape.movement = None;
        running
    }

    async fn preempt_work_for_environmental_escape(&mut self, now: Instant) {
        self.finish_debug_action("cancelled", "environmental_danger");
        self.finish_pending_facing("cancelled", "environmental_danger");
        self.cancel_travel_recovery(now);
        if let Some(active) = self.active_player_recovery.take() {
            self.maintenance_retry_after.insert(
                (active.selection.spell, active.selection.player),
                now + PLAYER_RECOVERY_RETRY,
            );
            self.last_maintenance_status = Some("player_recovery_preempted".into());
        }
        self.pending_quest_action = None;
        self.fishing = Default::default();
        self.pending_dismount = None;
        self.safety.caster_engagement.active = None;
        self.cancel_owned_gift_trade().await;
    }

    /// Confirmed harmful ground-effect exposure has its own priority, even if
    /// no creature is targeting the player. It leases the existing recovery
    /// movement/route planner; no direct movement or new combat action is sent.
    /// Unclassified nearby effects alone do not cancel ordinary recovery. An
    /// established escape remains held only while its exact source is still
    /// relevant or uncertain; unrelated unknown evidence cannot inherit it.
    pub(super) async fn tick_environmental_safety(&mut self, snapshot: &Snapshot) -> Option<bool> {
        let now = Instant::now();
        let effects = observed_hostile_ground_effects(snapshot, Millis::wall_clock_now().0);
        let position = snapshot
            .state
            .position
            .player
            .filter(|p| p.point.is_finite());
        let risk = position.map_or(GroundEffectRisk::Unknown, |p| effects.position_risk(p));
        let owned_escape = self
            .pending_movement
            .as_ref()
            .is_some_and(|m| self.owns_environmental_escape(m));
        let ground_control = self.environmental_ground_control(snapshot);
        self.safety.environmental_escape.observe(&effects, position);
        if !self.safety.environmental_escape.confirmed() {
            let running = !owned_escape
                || self
                    .relinquish_environmental_movement(
                        ground_control,
                        "environmental exposure cleared",
                    )
                    .await;
            self.clear_environmental_escape();
            return (!running).then_some(false);
        }
        if self.player_life_status() != PlayerLifeStatus::Alive
            || !snapshot.state.session.in_world
            || !self.state.runnable()
            || self.state.activation != ActivationStage::Act
        {
            return Some(true);
        }
        self.preempt_work_for_environmental_escape(now).await;
        let protected = self
            .safety
            .protection
            .is_some_and(|deadline| now < deadline);
        let owner = confirmed_death_risk_owner(&snapshot.state);
        let mut encounter = assess(
            snapshot,
            |entry, position| self.safety.death_risks.matches(owner, entry, position, now),
            protected,
        );
        encounter.decision = if risk == GroundEffectRisk::Intersects {
            "flee"
        } else {
            "hold"
        };
        encounter.reason = if risk == GroundEffectRisk::Intersects {
            "hostile_ground_effect"
        } else {
            "ground_effect_unconfirmed"
        };
        encounter.escape_routes.clear();
        self.safety.encounter = encounter;
        self.safety.mode = "environmental_escape";
        self.safety.last_assessed = Some(now);
        let event = (
            self.safety.mode,
            self.safety.encounter.attackers.first().map(|a| a.id),
            self.safety.encounter.player,
            self.safety.encounter.companions,
        );
        if self.safety.last_event != Some(event) {
            self.safety.last_event = Some(event);
            self.diagnostic(
                DiagnosticStream::Transition,
                "combat_survival_decision",
                self.safety.status(),
            );
        }
        let can_escape = ground_control
            && risk == GroundEffectRisk::Intersects
            && self.state.mission.permissions.contains(PermissionSet::MOVE)
            && self
                .movement_controller
                .as_ref()
                .is_some_and(|controller| controller.has_navigation_data());
        if can_escape
            && owned_escape
            && self.pending_movement.as_ref().is_some_and(|movement| {
                position.is_some_and(|from| from.map == movement.destination.map)
                    && effects.position_risk(movement.destination)
                        == GroundEffectRisk::ClearOfObserved
            })
        {
            // The existing grounded route/step checks validate the remaining
            // path against live hazard evidence. Do not restart it each tick.
            return Some(true);
        }
        if self.pending_movement.is_some()
            && !self
                .relinquish_environmental_movement(
                    ground_control,
                    "environmental safety took control",
                )
                .await
        {
            return Some(false);
        }
        if !can_escape {
            self.waiting(
                "environmental escape is waiting for confirmed grounded safety and navigation"
                    .into(),
            );
            return Some(true);
        }
        if let Some(running) = self.service_owned_stop().await {
            return Some(running);
        }
        let Some(position) = position else {
            return Some(true);
        };
        if self
            .safety
            .escape_retry
            .is_some_and(|deadline| now < deadline)
        {
            return Some(true);
        }
        let candidates = environmental_escape_candidates(
            position,
            &effects,
            &self.safety.encounter.escape_danger,
        )
        .into_iter()
        .filter(|&point| {
            !self
                .safety
                .escape_failures
                .blocked(WorldPosition { point, ..position }, now)
        })
        .collect::<Vec<_>>();
        if candidates.is_empty() {
            self.safety.escape_retry = Some(now + Duration::from_secs(2));
            self.waiting("no verified environmental escape destination available".into());
            return Some(true);
        }
        self.safety.encounter.escape_routes.clone_from(&candidates);
        if self.safety_route(MovementPurpose::Escape, candidates, 0.75) {
            self.safety.escape_retry = Some(now + Duration::from_secs(2));
            self.safety.environmental_escape.movement =
                self.pending_movement.as_ref().map(|m| m.runtime.id);
        }
        Some(true)
    }

    pub(super) async fn tick_safety(&mut self, snapshot: &Snapshot) -> Option<bool> {
        let now = Instant::now();
        let protected = self.safety.protection.is_some_and(|t| now < t);
        let player = confirmed_death_risk_owner(&snapshot.state);
        // Combat escape is governed by current danger, never mission direction.
        // The interrupted quest is replanned after recovery by the normal scheduler.
        let mut encounter = assess(
            snapshot,
            |entry, position| {
                self.safety
                    .death_risks
                    .matches(player, entry, position, now)
            },
            protected,
        );
        if let Some(position) = snapshot
            .state
            .control
            .active_position(snapshot.state.position.player)
        {
            encounter.escape_routes.retain(|&point| {
                !self
                    .safety
                    .escape_failures
                    .blocked(WorldPosition { point, ..position }, now)
            });
        }
        if self.observed_group_mission()
            && encounter.player == 0
            && encounter.companions == 0
            && !protected
            && !encounter.attackers.is_empty()
        {
            // Normal party pressure belongs to group pacing, not the solo
            // escape/Recovery path. Direct attacks still preempt group work.
            encounter.decision = "continue";
            encounter.reason = "group_pressure";
        }
        let can_plan_escape = self
            .movement_controller
            .as_ref()
            .is_some_and(|controller| controller.has_navigation_data());
        let active = self.pending_movement.as_ref().map(|m| m.purpose);
        let target = encounter.attackers.first().map(|e| e.id);
        let escaping = active == Some(MovementPurpose::Escape);
        let mode = if target.is_none() && protected {
            "recover"
        } else if !escaping
            && encounter.decision == "flee"
            && encounter.player > 0
            && (encounter.escape_routes.is_empty() || !can_plan_escape)
        {
            "defend_no_exit"
        } else if !escaping
            && encounter.player > 0
            && (encounter.decision == "flee" || protected)
            && self
                .safety
                .escape_retry
                .is_some_and(|deadline| now < deadline)
        {
            // No escape step is available this tick, but the player is still
            // under direct pressure. Let normal defense act while the route cools.
            "defend_escape_cooldown"
        } else if target.is_some()
            && (encounter.decision == "flee"
                || protected
                || (escaping && !encounter.can_end_escape_with_attackers(snapshot)))
        {
            "flee"
        } else {
            encounter.decision
        };
        let event = (mode, target, encounter.player, encounter.companions);
        self.safety.caster_engagement.observe(target.is_some(), now);
        if self
            .safety
            .caster_engagement
            .quiet_since
            .is_some_and(|since| now.saturating_duration_since(since) >= TACTICAL_ENCOUNTER_QUIET)
        {
            self.safety.escape_pet_recall = EscapePetRecall::default();
        }

        let tactical = active == Some(MovementPurpose::TacticalReposition);
        let keep_tactical = tactical && self.tactical_still_viable(snapshot, &encounter, now);
        self.safety.encounter = encounter;
        self.safety.mode = mode;
        self.safety.last_assessed = Some(now);
        if self.safety.last_event != Some(event) {
            self.safety.last_event = Some(event);
            self.diagnostic(
                DiagnosticStream::Transition,
                "combat_survival_decision",
                self.safety.status(),
            );
        }
        if keep_tactical {
            return Some(true);
        }
        if tactical
            && !self
                .stop_active_movement_for_handoff("tactical reposition yielded to defense")
                .await
                .driver_alive()
        {
            return Some(false);
        }
        self.safety.caster_engagement.active = None;
        if mode == "flee" && escaping {
            let redirect = snapshot
                .state
                .control
                .active_position(snapshot.state.position.player)
                .zip(self.pending_movement.as_ref())
                .is_some_and(|(from, m)| {
                    self.safety
                        .encounter
                        .redirect(from.point, m.destination.point)
                });
            if !redirect || self.safety.escape_retry.is_some_and(|t| now < t) {
                return Some(true);
            }
            self.diagnostic(
                DiagnosticStream::Transition,
                "combat_escape_redirect",
                self.safety.status(),
            );
        }
        if escaping
            || active == Some(MovementPurpose::CorpseRun)
            || matches!(mode, "flee" | "recover") && active.is_some()
        {
            if mode == "flee"
                && self.safety.encounter.player > 0
                && let Some(player) = self.active_mover_position()
            {
                self.defer_interrupted_turn_in_search(player);
            }
            if !self
                .stop_active_movement_for_handoff("survival state changed")
                .await
                .driver_alive()
            {
                return Some(false);
            }
        }
        match mode {
            "flee" => {
                self.pending_quest_action = None;
                self.finish_pending_facing("cancelled", "escape");
                if let Some(running) = self.service_owned_stop().await {
                    if !running {
                        return Some(false);
                    }
                    // No safe new ground route yet. Keep existing direct
                    // nonmovement defense available, without arming a cooldown.
                    return (self.safety.encounter.player == 0).then_some(true);
                }
                if self.safety.escape_retry.is_some_and(|t| now < t) {
                    return Some(true);
                }
                let routes = self.safety.encounter.escape_routes.clone();
                if routes.is_empty() || !can_plan_escape {
                    self.safety.escape_retry = Some(now + Duration::from_secs(2));
                    self.waiting("no safer escape route available".into());
                    return (self.safety.encounter.player == 0).then_some(true);
                }
                if self.safety_route(MovementPurpose::Escape, routes, 3.) {
                    self.safety.escape_retry = Some(now + Duration::from_secs(2));
                    Some(true)
                } else {
                    (self.safety.encounter.player == 0).then_some(true)
                }
            }
            "recover" => {
                self.service_protected_player_recovery(snapshot, now).await;
                Some(true)
            }
            "hold" => Some(true),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ground_effect_engine(with_navigation: bool) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        use wow_state::{
            entities::{EntityKind, EntityState},
            ground_effects::GroundEffectObservation,
        };
        let player = EntityId(1);
        let caster = EntityId(7);
        let effect = EntityId(8);
        let start = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(start);
        state.transport.attached = Some(false);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(start),
                health: Some((100, 100)),
                level: Some(10),
                power_type: Some(0),
                power: Some((100, 100)),
                ..Default::default()
            },
        );
        // The hostile caster is visible but not attacking the player (or pet).
        state.entities.0.insert(
            caster,
            EntityState {
                id: caster,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    point: Vec3::new(50., 0., 0.),
                    ..start
                }),
                hostile: true,
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            effect,
            EntityState {
                id: effect,
                position: Some(start),
                ground_effect: Some(Box::new(GroundEffectObservation {
                    caster,
                    spell_id: 5740,
                    position: start,
                    radius_yards: 5.,
                    server_cast_time_ms: None,
                    observed_at_ms: Millis::wall_clock_now().0,
                    expires_at_ms: None,
                })),
                ..Default::default()
            },
        );
        let (mut engine, messages) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        if with_navigation {
            // These tests validate the route lease, not simulated ground
            // traversal. Actual path/step safety is the existing controller.
            let directory = std::env::temp_dir();
            let terrain = wow_navigation::TerrainSampler::new(&directory).unwrap();
            engine.movement_controller = Some(
                wow_navigation::MovementController::new_with_mmaps(terrain, &directory).unwrap(),
            );
        }
        (engine, messages)
    }

    fn queue_voluntary_route(engine: &mut LaneEngine) -> MovementId {
        let destination = WorldPosition {
            map: 1,
            point: Vec3::new(40., 0., 0.),
            orientation: 0.,
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            1.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        engine.pending_movement.as_ref().unwrap().runtime.id
    }

    #[tokio::test]
    async fn hostile_ground_effect_without_attacker_preempts_and_reuses_escape_lease() {
        let (mut engine, mut output) = ground_effect_engine(true);
        let original = queue_voluntary_route(&mut engine);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(wow_policy::combat::engagement::attackers(&snapshot).is_empty());
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        assert!(
            engine.pending_movement.is_none(),
            "no escape motion while stop is unresolved"
        );
        assert!(
            engine.safety.escape_retry.is_none(),
            "unadmitted escape must not arm cooldown"
        );
        let WorkerToProxy::Action(stop) = output.try_recv().expect("actual preemption stop") else {
            panic!("expected stop");
        };
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        assert!(engine.safety.escape_retry.is_some());
        let escape = engine.pending_movement.as_ref().unwrap();
        let escape_id = escape.runtime.id;
        assert_ne!(escape_id, original);
        assert_eq!(escape.purpose, MovementPurpose::Escape);
        assert!(engine.owns_environmental_escape(escape));
        let effects = observed_hostile_ground_effects(&snapshot, Millis::wall_clock_now().0);
        assert_eq!(
            effects.position_risk(escape.destination),
            GroundEffectRisk::ClearOfObserved
        );
        assert!(effects.route_exits_danger(
            snapshot.state.position.player.unwrap(),
            &[escape.destination.point]
        ));
        assert_eq!(engine.safety.encounter.reason, "hostile_ground_effect");
        // No movement is emitted before the ordinary route planner/step
        // validation; only the previously owned route may be stopped.
        while let Ok(message) = output.try_recv() {
            if let WorkerToProxy::Action(action) = message {
                assert_eq!(action.command(), &GameplayCommand::StopMovement);
            }
        }
        assert_eq!(
            engine.tick_environmental_safety(&snapshot).await,
            Some(true)
        );
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().runtime.id,
            escape_id
        );
        // Exact authoritative disappearance releases only this escape lease.
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        let cleared = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&cleared).await, None);
        assert!(engine.pending_movement.is_none());
        assert!(!engine.safety.environmental_escape.confirmed());
    }

    #[tokio::test]
    async fn unclassified_ground_effect_does_not_preempt_but_missing_evidence_holds_established_escape()
     {
        let (mut engine, mut output) = ground_effect_engine(true);
        let existing = queue_voluntary_route(&mut engine);
        let caster = engine
            .state
            .authoritative
            .entities
            .0
            .remove(&EntityId(7))
            .unwrap();
        let unknown = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&unknown).await, None);
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().runtime.id,
            existing
        );
        assert!(output.try_recv().is_err());
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(caster.id, caster);
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        assert!(engine.pending_movement.is_none());
        assert!(engine.safety.escape_retry.is_none());
        let WorkerToProxy::Action(stop) = output.try_recv().expect("actual preemption stop") else {
            panic!("expected stop")
        };
        super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        assert!(engine.owns_environmental_escape(engine.pending_movement.as_ref().unwrap()));
        engine.state.authoritative.entities.0.remove(&EntityId(7));
        let unknown_again = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&unknown_again).await,
            Some(true)
        );
        assert!(engine.safety.environmental_escape.confirmed());
        assert!(
            engine.pending_movement.is_none(),
            "cannot continue a stale escape route without hazard evidence"
        );
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        let cleared = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&cleared).await, None);
        assert!(!engine.safety.environmental_escape.confirmed());
    }

    #[tokio::test]
    async fn unknown_replacement_cannot_inherit_removed_or_changed_exposure_source() {
        for reuse_guid in [false, true] {
            let (mut engine, mut output) = ground_effect_engine(true);
            let exposed = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
            assert!(engine.owns_environmental_escape(engine.pending_movement.as_ref().unwrap()));
            let mut unrelated = engine
                .state
                .authoritative
                .entities
                .0
                .remove(&EntityId(8))
                .unwrap();
            unrelated.id = if reuse_guid { EntityId(8) } else { EntityId(9) };
            // A different caster makes this replacement unclassified, even
            // if the dynamic object's GUID was reused and geometry is equal.
            unrelated.ground_effect.as_mut().unwrap().caster = EntityId(99);
            engine
                .state
                .authoritative
                .entities
                .0
                .insert(unrelated.id, unrelated);
            let replacement = Snapshot::from_state(&engine.state.authoritative);
            let effects = observed_hostile_ground_effects(&replacement, Millis::wall_clock_now().0);
            assert_eq!(
                effects.position_risk(replacement.state.position.player.unwrap()),
                GroundEffectRisk::Unknown
            );
            assert_eq!(engine.tick_environmental_safety(&replacement).await, None);
            let WorkerToProxy::Action(stop) =
                output.try_recv().expect("actual obsolete escape stop")
            else {
                panic!("expected stop")
            };
            assert_eq!(stop.command(), &GameplayCommand::StopMovement);
            assert!(!engine.safety.environmental_escape.confirmed());
            assert!(engine.pending_movement.is_none());
            // Further ordinary work is no longer captured after exact stop proof.
            super::super::tests::settle_test_owned_stop(&mut engine, &stop).await;
            let work = queue_voluntary_route(&mut engine);
            assert_eq!(engine.tick_environmental_safety(&replacement).await, None);
            assert_eq!(engine.pending_movement.as_ref().unwrap().runtime.id, work);
        }
    }

    #[tokio::test]
    async fn old_visible_but_clear_source_cannot_inherit_unrelated_unknown() {
        let (mut engine, mut output) = ground_effect_engine(true);
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        let outside = WorldPosition {
            point: Vec3::new(20., 0., 0.),
            ..exposed.state.position.player.unwrap()
        };
        engine.state.authoritative.position.player = Some(outside);
        let mut unrelated = engine
            .state
            .authoritative
            .entities
            .0
            .get(&EntityId(8))
            .unwrap()
            .clone();
        unrelated.id = EntityId(9);
        unrelated.position = Some(outside);
        let effect = unrelated.ground_effect.as_mut().unwrap();
        effect.position = outside;
        effect.caster = EntityId(99);
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(unrelated.id, unrelated);
        let replacement = Snapshot::from_state(&engine.state.authoritative);
        let effects = observed_hostile_ground_effects(&replacement, Millis::wall_clock_now().0);
        assert_eq!(effects.position_risk(outside), GroundEffectRisk::Unknown);
        assert_eq!(engine.tick_environmental_safety(&replacement).await, None);
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(a)) if a.command() == &GameplayCommand::StopMovement)
        );
        assert!(!engine.safety.environmental_escape.confirmed());
        assert!(engine.pending_movement.is_none());
    }

    #[tokio::test]
    async fn environmental_clear_releases_local_exposure_even_if_stop_driver_closed() {
        let (mut engine, output) = ground_effect_engine(true);
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        drop(output);
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        let cleared = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            engine.tick_environmental_safety(&cleared).await,
            Some(false)
        );
        assert!(!engine.safety.environmental_escape.confirmed());
        assert!(engine.pending_movement.is_none());
    }

    #[tokio::test]
    async fn environmental_fence_clears_only_matching_owned_movement_without_dispatch() {
        for replace_movement in [false, true] {
            let (mut engine, mut output) = ground_effect_engine(true);
            let exposed = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
            assert!(engine.owns_environmental_escape(engine.pending_movement.as_ref().unwrap()));
            let replacement = replace_movement.then(|| queue_voluntary_route(&mut engine));
            engine.clear_environmental_escape();
            assert_eq!(
                engine.pending_movement.as_ref().map(|m| m.runtime.id),
                replacement
            );
            assert!(!engine.safety.environmental_escape.confirmed());
            assert!(
                output.try_recv().is_err(),
                "fence revocation must not send a movement command"
            );
        }
    }

    #[tokio::test]
    async fn missing_pose_holds_only_an_exact_visible_source() {
        let (mut engine, _) = ground_effect_engine(true);
        let exposed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&exposed).await, Some(true));
        engine.state.authoritative.position.player = None;
        let missing = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&missing).await, Some(true));
        assert!(engine.safety.environmental_escape.confirmed());
        engine.state.authoritative.entities.0.remove(&EntityId(8));
        let removed = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_environmental_safety(&removed).await, None);
        assert!(!engine.safety.environmental_escape.confirmed());
    }

    #[tokio::test]
    async fn large_confirmed_ground_effect_keeps_escape_candidates_bounded() {
        let (mut engine, _) = ground_effect_engine(true);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(8))
            .unwrap()
            .ground_effect
            .as_mut()
            .unwrap()
            .radius_yards = 80.;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        let start = snapshot.state.position.player.unwrap();
        let effects = observed_hostile_ground_effects(&snapshot, Millis::wall_clock_now().0);
        let candidates = environmental_escape_candidates(start, &effects, &[]);
        assert!(!candidates.is_empty());
        assert!(candidates.len() <= MAX_ESCAPE_FAILURES);
        assert!(
            candidates
                .iter()
                .all(|&candidate| effects.route_exits_danger(start, &[candidate]))
        );
    }

    #[tokio::test]
    async fn environmental_escape_without_nav_or_ground_control_holds_without_moving() {
        for with_navigation in [false, true] {
            let (mut engine, mut output) = ground_effect_engine(with_navigation);
            if with_navigation {
                // A controlled mover is not the confirmed grounded player.
                engine.state.authoritative.control.mover = Some(EntityId(33));
            }
            let snapshot = Snapshot::from_state(&engine.state.authoritative);
            assert_eq!(
                engine.tick_environmental_safety(&snapshot).await,
                Some(true)
            );
            assert!(engine.pending_movement.is_none());
            assert!(engine.safety.environmental_escape.confirmed());
            assert!(output.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn active_quest_destination_does_not_bias_combat_escape() {
        use wow_state::entities::{EntityKind, EntityState};
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(1);
        authoritative.position.player = Some(Default::default());
        authoritative.capabilities.class_id = Some(9);
        authoritative.entities.0.insert(
            EntityId(1),
            EntityState {
                level: Some(7),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        for i in 2..7 {
            let id = EntityId(i);
            authoritative.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Unit,
                    target: Some(EntityId(1)),
                    level: Some(7),
                    position: Some(WorldPosition {
                        point: Vec3::new(3., 0., 0.),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        let snapshot = Snapshot::from_state(&authoritative);
        let baseline = assess(&snapshot, |_, _| false, false);
        assert_eq!(baseline.decision, "flee");
        for y in [-85., 85.] {
            let (mut engine, _output) = super::super::tests::test_engine(
                Mission::quest(MissionId(1)),
                authoritative.clone(),
            );
            let destination = WorldPosition {
                point: Vec3::new(-80., y, 0.),
                ..Default::default()
            };
            let work = engine.set_work(QuestWorkKey::TravelToObjective {
                quest: 100,
                objective: 0,
                destination,
            });
            engine.queue_world_movement(
                destination,
                3.,
                None,
                PlanOrigin::SystemPolicy,
                work,
                MovementPurpose::SearchArea,
            );
            let _ = engine.tick_safety(&snapshot).await;
            assert_eq!(
                engine.safety.encounter.escape_routes,
                baseline.escape_routes
            );
            assert!(engine.safety.encounter.escape_routes[0].x < 0.);
            assert!(escape_route_is_safe(
                Vec3::default(),
                &engine.safety.encounter.escape_routes[..1],
                &engine.safety.encounter.escape_danger
            ));
        }
    }

    #[tokio::test]
    async fn active_escape_reassesses_new_opponents_and_yields_once_danger_clears() {
        use wow_state::entities::{EntityKind, EntityState};

        let player = EntityId(1);
        let start = WorldPosition {
            map: 1,
            ..Default::default()
        };
        let enemy = |id, x| EntityState {
            id: EntityId(id),
            kind: EntityKind::Unit,
            hostile: true,
            target: Some(player),
            unit_flags: Some(0x0008_0000),
            health: Some((100, 100)),
            level: Some(10),
            position: Some(WorldPosition {
                point: Vec3::new(x, 0., 0.),
                ..start
            }),
            ..Default::default()
        };
        let mut authoritative = wow_state::AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(start);
        authoritative.capabilities.class_id = Some(3);
        authoritative.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(start),
                health: Some((100, 100)),
                level: Some(10),
                power_type: Some(0),
                power: Some((90, 100)),
                ..Default::default()
            },
        );
        authoritative.entities.0.insert(EntityId(9), enemy(9, 5.));
        let (_, rx) = mpsc::channel(1);
        let (tx, mut output) = mpsc::channel(8);
        let mut engine = LaneEngine::new(
            LaneState {
                lane: LaneId(1),
                worker: WorkerGeneration(1),
                ownership: OwnershipGeneration::ZERO,
                movement_epoch: MovementEpoch::ZERO,
                mission: Mission::quest(MissionId(1)),
                mission_revision: MissionRevision::ZERO,
                permission_revision: PermissionRevision::ZERO,
                pause: PauseReasons::empty(),
                activation: ActivationStage::Act,
                authoritative,
                activity: crate::activity::ActivityArbiter::default(),
            },
            rx,
            tx,
        );
        let destination = WorldPosition {
            point: Vec3::new(-15., 0., 0.),
            ..start
        };
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            3.,
            None,
            PlanOrigin::Recovery,
            work,
            MovementPurpose::Escape,
        );
        // Missing resource evidence must not drop an existing escape lease.
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .power = None;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_safety(&snapshot).await, Some(true));
        assert!(engine.pending_movement.is_some());
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&player)
            .unwrap()
            .power = Some((90, 100));
        engine
            .state
            .authoritative
            .entities
            .0
            .insert(EntityId(10), enemy(10, 8.));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(engine.tick_safety(&snapshot).await, Some(true));
        assert_eq!(engine.safety.encounter.attackers.len(), 2);
        assert!(engine.pending_movement.is_some());
        // The second creature switches away. The remaining observed opponent
        // warrants defense, not a continued retreat toward a now-stale goal.
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(10))
            .unwrap()
            .target = Some(EntityId(99));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_safety(&snapshot).await.is_none());
        assert!(engine.pending_movement.is_none());
        assert_eq!(engine.safety.encounter.attackers.len(), 1);
        assert_eq!(engine.safety.encounter.decision, "continue");
        assert!(
            matches!(output.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::StopMovement)
        );
    }

    #[test]
    fn caster_reposition_attempt_is_not_rearmed_by_deadline_or_target_switch() {
        let now = Instant::now();
        let mut engagement = CasterEngagement::default();
        engagement.begin(EntityId(1), 686, now);
        assert_eq!(
            engagement.active,
            Some((EntityId(1), 686, now + TACTICAL_REPOSITION_BUDGET))
        );
        engagement.observe(true, now + Duration::from_secs(8));
        assert!(engagement.tried);
        engagement.observe(false, now + Duration::from_secs(9));
        engagement.observe(true, now + Duration::from_secs(10));
        assert!(engagement.tried, "brief loss of sight cannot rearm a move");
        engagement.observe(false, now + Duration::from_secs(11));
        engagement.observe(true, now + Duration::from_secs(16));
        assert!(!engagement.tried);
    }

    #[test]
    fn repeated_death_risk_expires_and_remains_scoped_to_character_and_area() {
        let mut risks = DeathRisks::default();
        let now = Instant::now();
        let owner = EntityId(1);
        let position = WorldPosition {
            map: 1,
            ..Default::default()
        };
        risks.record(owner, 587, position, now);
        let shifted = WorldPosition {
            point: Vec3::new(20., 0., 0.),
            ..position
        };
        let repeated = now + Duration::from_secs(60);
        risks.record(owner, 587, shifted, repeated);
        assert_eq!(risks.recent.len(), 1);
        assert_eq!(risks.recent[0].position, position);
        let active = now + DEATH_RISK_TTL;
        assert!(risks.matches(Some(owner), 587, Some(position), active));
        assert!(!risks.matches(Some(EntityId(2)), 587, Some(position), active));
        assert!(!risks.matches(Some(owner), 588, Some(position), active));
        assert!(!risks.matches(Some(owner), 587, None, active));
        assert!(!risks.matches(Some(owner), 587, Some(position), repeated + DEATH_RISK_TTL));
        for entry in 1..=MAX_DEATH_RISKS as u32 {
            risks.record(owner, entry, position, repeated);
        }
        assert_eq!(risks.recent.len(), MAX_DEATH_RISKS);
        assert!(!risks.matches(Some(owner), 587, Some(position), repeated));
    }

    #[test]
    fn corpse_approach_failure_is_exact_scoped_finite_and_does_not_cover_other_targets() {
        let now = Instant::now();
        let context = wow_navigation::GroundPreviewContext {
            stamp: ValidityStamp::default(),
            character: 3177,
        };
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(1., 2., 3.),
            orientation: 0.,
        };
        let corpse = WorldPosition {
            point: Vec3::new(20., 30., 4.),
            ..origin
        };
        let destination = WorldPosition {
            point: Vec3::new(21., 31., 4.),
            ..origin
        };
        let failed = CorpseApproachFailure {
            context,
            generation: 7,
            corpse,
            origin,
            destination,
            expires: now + Duration::from_secs(30),
        };
        let mut refreshed = context;
        refreshed.stamp.state = refreshed.stamp.state.next();
        assert!(failed.matches(refreshed, 7, corpse, origin, now));
        assert!(!failed.matches(context, 8, corpse, origin, now));
        assert!(!failed.matches(context, 7, WorldPosition { map: 1, ..corpse }, origin, now));
        assert!(!failed.matches(
            context,
            7,
            corpse,
            WorldPosition {
                point: Vec3::new(2., 2., 3.),
                ..origin
            },
            now
        ));
        assert!(!failed.matches(context, 7, corpse, origin, now + Duration::from_secs(30)));
        refreshed.stamp.ownership = refreshed.stamp.ownership.next();
        assert!(!failed.matches(refreshed, 7, corpse, origin, now));
        assert!(!failed.matches(
            wow_navigation::GroundPreviewContext {
                character: 3178,
                ..context
            },
            7,
            corpse,
            origin,
            now
        ));
        assert_eq!(failed.destination, destination);
        assert_ne!(failed.destination, corpse);
    }

    #[test]
    fn failed_escape_exit_cooldowns_are_local_timed_and_bounded() {
        let mut failures = EscapeFailures::default();
        let now = Instant::now();
        let at = |map, x, z| WorldPosition {
            map,
            point: Vec3::new(x, 0., z),
            ..Default::default()
        };
        failures.record(at(1, 0., 0.), now);
        assert!(failures.blocked(at(1, 2., 4.), now));
        assert!(!failures.blocked(at(1, 5., 0.), now));
        assert!(!failures.blocked(at(2, 2., 0.), now));
        assert!(!failures.blocked(at(1, 2., 6.), now));
        assert!(!failures.blocked(at(1, 0., 0.), now + ESCAPE_FAILURE_TTL));
        for i in 1..=MAX_ESCAPE_FAILURES {
            failures.record(at(1, i as f32 * 8., 0.), now);
        }
        assert_eq!(failures.0.len(), MAX_ESCAPE_FAILURES);
        assert!(!failures.blocked(at(1, 0., 0.), now));
    }

    #[test]
    fn unanswered_reclaims_tighten_radius_with_bounded_retries() {
        let mut safety = Safety::default();
        let now = Instant::now();
        for radius in [18., 10., 5.] {
            assert!(safety.retry_closer(now));
            assert_eq!(safety.reclaim_radius(), radius);
            assert!(safety.reclaim_waiting(now));
            assert!(!safety.reclaim_waiting(now + Duration::from_secs(11)));
        }
        assert!(!safety.retry_closer(now));
        safety.reset_route();
        assert_eq!(safety.reclaim_radius(), 32.);
    }
    #[test]
    fn death_request_reserve_preserves_actual_send_budget_on_pre_send_failure() {
        let mut safety = Safety::default();
        let now = Instant::now();
        for i in 0..12 {
            assert!(safety.release_due(now + Duration::from_secs(20 * i)));
            assert!(!safety.release_exhausted());
            assert!(!safety.query_exhausted());
            assert!(safety.query_due(now + Duration::from_secs(20 * i)));
        }
        assert_eq!(safety.release.attempts, 0);
        assert_eq!(safety.query.attempts, 0);
        for i in 0..8 {
            let at = now + Duration::from_secs(400 * (i + 1));
            if i < 3 {
                assert!(safety.release_due(at));
                safety.release.record_sent();
            }
            assert!(safety.query_due(at));
            safety.query.record_sent();
        }
        assert!(safety.release_exhausted() && safety.query_exhausted());
    }

    #[test]
    fn release_waits_for_ghost_and_retries_are_bounded() {
        let mut s = Safety::default();
        let now = Instant::now();
        for i in 0..3 {
            assert!(s.release_due(now + Duration::from_secs(20 * i)));
            s.release.record_sent();
        }
        assert!(!s.release_due(now + Duration::from_secs(90)));
        s.transition(PlayerLifeStatus::Ghost, Some(PlayerLifeStatus::Dead));
        assert!(!s.settled(now));
        assert!(s.settled(now + Duration::from_secs(11)));
        s.transition(PlayerLifeStatus::Alive, Some(PlayerLifeStatus::Ghost));
        assert!(s.protection.is_some());
        s.transition(PlayerLifeStatus::Dead, Some(PlayerLifeStatus::Alive));
        assert!(s.release_due(Instant::now()));
    }
}
