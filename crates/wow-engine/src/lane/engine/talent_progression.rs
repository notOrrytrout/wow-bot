//! Default-off, character-scoped coordinator for one reviewed talent point.
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use wow_infra::config::runtime_data::CharacterDevelopmentTuning;
use wow_policy::talents::{
    TalentBlocked, TalentConfirmation, TalentEvidence, TalentGate, TalentPoint, TalentScope,
    confirm_point, historical_builds, next_point, reviewed_build, stock_catalog, talent_evidence,
};
use wow_state::{AuthoritativeState, capabilities::TalentRank};

const CONFIRM_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_FAILED_ATTEMPTS: u8 = 3;

#[derive(Default)]
pub(super) struct TalentFlow {
    scope: Option<TalentScope>,
    last_key: Option<(TalentScope, u64, u16, Option<u8>)>,
    candidate: Option<(u8, TalentPoint)>,
    attempted: Option<u64>,
    pending: Option<PendingPoint>,
    failures: u8,
    retry_at: Option<Instant>,
    result: Option<Value>,
    result_dirty: bool,
    build: Option<Value>,
    available: Option<Value>,
    preview: Option<Value>,
    pub authorized_tree: Option<u8>,
}

pub(super) struct PendingPoint {
    pub scope: TalentScope,
    pub revision: u64,
    pub tree: u8,
    pub point: TalentPoint,
    level: u16,
    group_count: u8,
    unspent: Option<u32>,
    ranks: Vec<TalentRank>,
    deadline: Instant,
}

impl PendingPoint {
    fn before(&self) -> TalentEvidence<'_> {
        TalentEvidence {
            scope: self.scope,
            revision: self.revision,
            level: self.level,
            group_count: self.group_count,
            free_points: self.unspent,
            ranks: Some(&self.ranks),
        }
    }
}

impl TalentFlow {
    // Cache preview per talent revision and observed level, not per movement/aura tick.
    pub fn refresh(
        &mut self,
        state: &AuthoritativeState,
        config: CharacterDevelopmentTuning,
        now: Instant,
    ) {
        let Some(seen) = talent_evidence(state) else {
            self.cancel_pending("talent_state_unknown");
            self.last_key = None;
            self.candidate = None;
            self.build = None;
            self.available = None;
            self.preview = None;
            return;
        };
        if self.scope != Some(seen.scope) {
            *self = Self {
                scope: Some(seen.scope),
                ..Default::default()
            };
        }
        if let Some(pending) = self.pending.take() {
            match confirm_point(pending.before(), seen, pending.point) {
                TalentConfirmation::Confirmed => {
                    self.failures = 0;
                    self.retry_at = None;
                    self.result_dirty = true;
                    self.result = Some(
                        json!({"status":"confirmed","talent":pending.point.talent_id,"rank":pending.point.requested_rank}),
                    );
                }
                TalentConfirmation::Cancelled => {
                    self.result_dirty = true;
                    self.result = Some(
                        json!({"status":"cancelled","reason":"observed_talent_state_changed","talent":pending.point.talent_id}),
                    );
                    // Do not spend another point in the same observation that
                    // revealed intervening player input or a reset.
                    self.attempted = Some(seen.revision);
                }
                TalentConfirmation::Waiting if now < pending.deadline => {
                    self.pending = Some(pending)
                }
                TalentConfirmation::Waiting => self.fail("confirmation_timeout", now),
            }
        }

        let key = (
            seen.scope,
            seen.revision,
            seen.level,
            config.specialization_tree,
        );
        if self.last_key == Some(key) {
            return;
        }
        self.last_key = Some(key);
        self.candidate = None;
        self.build = None;
        self.available = Some(json!(
            historical_builds()
                .iter()
                .filter(|b| b.class_id == seen.scope.class)
                .map(|b| json!({"name":b.name,"tree":b.specialization,
                "approved":b.missing_prerequisite_for.is_empty(),
                "missing_prerequisites_for":b.missing_prerequisite_for}))
                .collect::<Vec<_>>()
        ));

        let populated = seen.ranks.is_some_and(|ranks| !ranks.is_empty());
        let (tree, source) = if populated {
            (
                state.capabilities.specialization_tree,
                "observed_existing_talents",
            )
        } else {
            (config.specialization_tree, "configured_fresh_character")
        };
        let Some(tree) = tree else {
            self.preview = Some(json!({"status":"blocked","reason":if populated {
                "existing_specialization_ambiguous"
            } else {
                "no_approved_tree_selected"
            }}));
            return;
        };
        let Some(build) = reviewed_build(seen.scope.class, tree) else {
            self.preview =
                Some(json!({"status":"blocked","reason":"build_not_approved","tree":tree}));
            return;
        };
        self.build = Some(json!({"name":build.name,"tree":tree,"selection_source":source}));
        let gate = TalentGate {
            enabled: true,
            permitted: true,
            alive_and_idle: true,
            ..Default::default()
        };
        match next_point(seen, gate, stock_catalog(), &build.targets) {
            Ok(point) => {
                self.preview = Some(
                    json!({"status":"eligible","talent":point.talent_id,"rank":point.requested_rank}),
                );
                self.candidate = Some((tree, point));
            }
            Err(reason) => {
                let reason = match reason {
                    TalentBlocked::LevelTooLow => "talents_unlock_at_level_10",
                    TalentBlocked::NoPoints => "no_unspent_points",
                    TalentBlocked::UnknownState => "talent_state_unknown",
                    TalentBlocked::ConflictingBuild => "existing_build_conflict",
                    TalentBlocked::InvalidBuild | TalentBlocked::InvalidCatalog => {
                        "invalid_reviewed_build"
                    }
                    TalentBlocked::NoEligiblePoint => "no_eligible_point",
                    _ => "talent_gate_blocked",
                };
                self.preview = Some(json!({"status":"blocked","reason":reason}));
            }
        }
    }

    pub fn prepare(
        &mut self,
        state: &AuthoritativeState,
        config: CharacterDevelopmentTuning,
        now: Instant,
    ) -> Option<PendingPoint> {
        if !config.auto_talents
            || self.pending.is_some()
            || self.failures >= MAX_FAILED_ATTEMPTS
            || self.retry_at.is_some_and(|until| now < until)
        {
            return None;
        }
        let seen = talent_evidence(state)?;
        if self.attempted == Some(seen.revision)
            || self.last_key
                != Some((
                    seen.scope,
                    seen.revision,
                    seen.level,
                    config.specialization_tree,
                ))
        {
            return None;
        }
        let (tree, point) = self.candidate?;
        self.attempted = Some(seen.revision);
        Some(PendingPoint {
            scope: seen.scope,
            revision: seen.revision,
            tree,
            point,
            level: seen.level,
            group_count: seen.group_count,
            unspent: seen.free_points,
            ranks: seen.ranks?.to_vec(),
            deadline: now + CONFIRM_TIMEOUT,
        })
    }

    pub fn dispatched(&mut self, pending: PendingPoint) {
        self.result_dirty = true;
        self.result = Some(
            json!({"status":"awaiting_confirmation","talent":pending.point.talent_id,"rank":pending.point.requested_rank}),
        );
        self.pending = Some(pending);
    }

    pub fn cancel_pending(&mut self, reason: &'static str) {
        self.authorized_tree = None;
        if self.pending.take().is_some() {
            self.result_dirty = true;
            self.result = Some(json!({"status":"cancelled","reason":reason}));
        }
    }

    pub fn fail(&mut self, reason: &'static str, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.retry_at =
            Some(now + Duration::from_secs(2 << self.failures.min(MAX_FAILED_ATTEMPTS)));
        self.result =
            Some(json!({"status":"not_confirmed","reason":reason,"failed_attempts":self.failures}));
    }

    pub fn take_result_event(&mut self) -> Option<Value> {
        std::mem::take(&mut self.result_dirty)
            .then(|| self.result.clone())
            .flatten()
    }

    pub fn report(
        &self,
        state: &AuthoritativeState,
        config: CharacterDevelopmentTuning,
        now: Instant,
    ) -> Value {
        let caps = &state.capabilities;
        json!({
            "auto_talents":config.auto_talents,"active_group":caps.active_talent_group,
            "group_count":caps.talent_group_count,"unspent_points":caps.unspent_talent_points,
            "provenance":caps.talent_observation,"ranks":caps.talent_observation.map(|_| &caps.active_talents),
            "specialization_tree":caps.specialization_tree,"active_glyphs":caps.active_glyph_properties,
            "groups":caps.talent_groups,
            "build":self.build,"available":self.available,"next":self.preview,
            "validate":self.preview,"result":self.result,
            "retry_after_ms":self.retry_at.and_then(|at| at.checked_duration_since(now)).map(|d| d.as_millis())
        })
    }
}
