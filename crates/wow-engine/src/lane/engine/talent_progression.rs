//! Default-off, character-scoped coordinator for one reviewed talent point.
use serde_json::{Value, json};
use std::time::Instant;
use wow_infra::config::runtime_data::CharacterDevelopmentTuning;
use wow_policy::talents::{
    TalentBlocked, TalentConfirmation, TalentEvidence, TalentGate, TalentPoint, TalentScope,
    confirm_point, historical_builds, next_point, reviewed_build, stock_catalog, talent_evidence,
};
use wow_state::{AuthoritativeState, capabilities::TalentRank};

const MAX_FAILED_ATTEMPTS: u8 = 3;

#[derive(Default)]
pub(super) struct TalentFlow {
    scope: Option<TalentScope>,
    last_key: Option<(TalentScope, u64, u16, Option<u8>)>,
    candidate: Option<(u8, TalentPoint)>,
    attempted: Option<u64>,
    pending: Option<PendingPoint>,
    failures: u8,
    result: Option<Value>,
    result_dirty: bool,
    build: Option<Value>,
    available: Option<Value>,
    preview: Option<Value>,
    observed_populated_group: bool,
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
        _now: Instant,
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
            let changed_active_group = self.scope.is_some_and(|old| {
                old.character == seen.scope.character
                    && old.session == seen.scope.session
                    && old.class == seen.scope.class
                    && old.group != seen.scope.group
            });
            let pending = self.pending.take();
            *self = Self {
                scope: Some(seen.scope),
                // Never reuse the update announcing a tab switch to spend a
                // point. Wait for a newer authoritative active-tab snapshot.
                attempted: (changed_active_group || pending.is_some()).then_some(seen.revision),
                ..Default::default()
            };
            if let Some(pending) = pending {
                self.result_dirty = true;
                self.result = Some(json!({
                    "status":"cancelled",
                    "reason":"talent_scope_changed",
                    "talent":pending.point.talent_id,
                    "previous_group":pending.scope.group,
                    "active_group":seen.scope.group,
                }));
            }
        }
        if let Some(pending) = self.pending.take() {
            match confirm_point(pending.before(), seen, pending.point) {
                TalentConfirmation::Confirmed => {
                    self.failures = 0;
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
                TalentConfirmation::Waiting => self.pending = Some(pending),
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
        self.observed_populated_group |= populated;
        if !populated && (seen.group_count > 1 || self.observed_populated_group) {
            // A fresh-character preference does not authorize an empty dual
            // spec tab or a reset of a build observed earlier in this scope.
            self.preview = Some(json!({
                "status":"blocked","reason":if seen.group_count > 1 {
                    "empty_dual_spec_group_needs_review"
                } else {
                    "emptied_build_needs_review"
                },
            }));
            return;
        }
        let (tree, source) = if populated {
            (
                state.capabilities.specialization_tree,
                "observed_existing_talents",
            )
        } else {
            (
                config.specialization_tree,
                "character_development_preference",
            )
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
        _now: Instant,
    ) -> Option<PendingPoint> {
        if !config.auto_talents || self.pending.is_some() || self.failures >= MAX_FAILED_ATTEMPTS {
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
        if self.pending.is_some() {
            // Losing the ability to own scheduler work does not prove whether
            // a previously queued point was applied. Keep exact scope/revision
            // correlation until an observed talent-state result or scope change.
            let deferred = json!({"status":"deferred","reason":reason});
            if self.result.as_ref() != Some(&deferred) {
                self.result_dirty = true;
                self.result = Some(deferred);
            }
        }
    }

    pub fn fail(&mut self, reason: &'static str, _now: Instant) {
        self.failures = self.failures.saturating_add(1);
        self.result_dirty = true;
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
        _now: Instant,
    ) -> Value {
        let caps = &state.capabilities;
        json!({
            "auto_talents":config.auto_talents,"active_group":caps.active_talent_group,
            "group_count":caps.talent_group_count,"unspent_points":caps.unspent_talent_points,
            "provenance":caps.talent_observation,"ranks":caps.talent_observation.map(|_| &caps.active_talents),
            "specialization_tree":caps.specialization_tree,"intended_specialization_tree":config.specialization_tree,"active_glyphs":caps.active_glyph_properties,
            "groups":caps.talent_groups,
            "build":self.build,"available":self.available,"next":self.preview,
            "validate":self.preview,"result":self.result,
            "pending_confirmation":self.pending.is_some()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::{LaneMessage, engine::LaneEngine};
    use wow_control_proto::WorkerToProxy;
    use wow_domain::{EntityId, GameplayCommand, Mission, MissionId, WorldPosition};
    use wow_state::{
        ProtocolObservation,
        capabilities::TalentGroupSnapshot,
        entities::{EntityKind, EntityState},
        reduce,
    };

    const WARRIOR: EntityId = EntityId(71);

    fn rank(talent_id: u32, rank: u8) -> TalentRank {
        TalentRank { talent_id, rank }
    }

    fn warrior() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: WARRIOR.0,
                position: Some(WorldPosition::default()),
            },
        );
        reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 1 });
        state.entities.0.insert(
            WARRIOR,
            EntityState {
                id: WARRIOR,
                kind: EntityKind::Player,
                level: Some(40),
                health: Some((100, 100)),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        state.auras.by_entity.entry(WARRIOR).or_default();
        state
    }

    fn talents(points: Option<u32>, active: u8, ranks: &[Vec<TalentRank>]) -> ProtocolObservation {
        ProtocolObservation::PlayerTalents {
            unspent_points: points,
            group_count: Some(ranks.len() as u8),
            active_group: Some(active),
            talents: ranks[usize::from(active)].clone(),
            glyph_properties: Some(Vec::new()),
            groups: Some(
                ranks
                    .iter()
                    .map(|talents| TalentGroupSnapshot {
                        talents: talents.clone(),
                        glyph_properties: Vec::new(),
                    })
                    .collect(),
            ),
        }
    }

    fn automatic_engine(
        observation: ProtocolObservation,
    ) -> (LaneEngine, tokio::sync::mpsc::Receiver<WorkerToProxy>) {
        let mut state = warrior();
        reduce(&mut state, observation);
        let (mut engine, out) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        engine.runtime_tuning.character_development = CharacterDevelopmentTuning {
            auto_talents: true,
            specialization_tree: Some(0),
        };
        (engine, out)
    }

    fn report(engine: &LaneEngine) -> Value {
        engine.talent_flow.report(
            &engine.state.authoritative,
            engine.runtime_tuning.character_development,
            Instant::now(),
        )
    }

    fn learn(out: &mut tokio::sync::mpsc::Receiver<WorkerToProxy>) -> (u32, u8, u8, u8, u64) {
        let WorkerToProxy::Action(action) = out.try_recv().expect("validated talent command")
        else {
            panic!("expected an action")
        };
        let GameplayCommand::LearnTalent {
            talent,
            rank,
            tree,
            active_group,
            observation_revision,
            ..
        } = *action.command()
        else {
            panic!("expected a typed talent spend")
        };
        (talent, rank, tree, active_group, observation_revision.get())
    }

    #[tokio::test]
    async fn pending_point_yields_without_reissue_after_suspension_and_unchanged_evidence() {
        let (mut engine, mut out) = automatic_engine(talents(Some(31), 0, &[vec![]]));
        assert_eq!(engine.tick_character_development().await, Some(true));
        let (pending, requested_rank, _, _, _) = learn(&mut out);
        engine.talent_flow.cancel_pending("paused");
        assert_eq!(engine.tick_character_development().await, None);
        assert!(out.try_recv().is_err());
        engine
            .handle(LaneMessage::Observation(talents(Some(31), 0, &[vec![]])))
            .await;
        assert_eq!(engine.tick_character_development().await, None);
        assert!(out.try_recv().is_err());
        engine
            .handle(LaneMessage::Observation(talents(
                Some(30),
                0,
                &[vec![rank(pending, requested_rank)]],
            )))
            .await;
        assert_eq!(report(&engine)["result"]["status"], "confirmed");
        assert_eq!(report(&engine)["pending_confirmation"], false);
    }

    #[tokio::test]
    async fn manual_compatible_rank_cancels_pending_then_uses_fresh_points() {
        let (mut engine, mut out) = automatic_engine(talents(Some(31), 0, &[vec![]]));
        assert_eq!(engine.tick_character_development().await, Some(true));
        let (pending, _, _, _, old_revision) = learn(&mut out);
        let alternative = [124, 127]
            .into_iter()
            .find(|talent| *talent != pending)
            .unwrap();
        let active = [vec![rank(alternative, 0)]];
        engine
            .handle(LaneMessage::Observation(talents(Some(30), 0, &active)))
            .await;
        let after = report(&engine);
        assert_eq!(after["result"]["status"], "cancelled");
        assert_eq!(after["result"]["reason"], "observed_talent_state_changed");
        assert_eq!(after["ranks"][0]["talent_id"], alternative);
        assert_eq!(engine.tick_character_development().await, None);
        assert!(out.try_recv().is_err());

        engine
            .handle(LaneMessage::Observation(talents(None, 0, &active)))
            .await;
        assert_eq!(
            engine.tick_character_development().await,
            None,
            "unknown free points are not inferred"
        );
        assert!(out.try_recv().is_err());

        engine
            .handle(LaneMessage::Observation(talents(Some(30), 0, &active)))
            .await;
        let observed = engine
            .state
            .authoritative
            .capabilities
            .talent_observation
            .unwrap();
        assert_eq!(engine.tick_character_development().await, Some(true));
        let (_, _, tree, group, revision) = learn(&mut out);
        assert_eq!((tree, group), (0, 0));
        assert_eq!(revision, observed.observation_revision.get());
        assert!(revision > old_revision);
    }

    #[tokio::test]
    async fn dual_spec_switch_ignores_inactive_confirmation_and_replans_for_active_build() {
        // Both groups have an observed starter. The fresh-character default
        // is Arms, but the second group is already Fury.
        let initial = [vec![rank(124, 0)], vec![rank(2250, 0)]];
        let (mut engine, mut out) = automatic_engine(talents(Some(30), 0, &initial));
        assert_eq!(engine.tick_character_development().await, Some(true));
        let (pending, wanted_rank, _, group, old_revision) = learn(&mut out);
        assert_eq!(group, 0);
        let mut switched = initial.clone();
        switched[0].retain(|learned| learned.talent_id != pending);
        switched[0].push(rank(pending, wanted_rank));
        engine
            .handle(LaneMessage::Observation(talents(Some(30), 1, &switched)))
            .await;
        let after = report(&engine);
        assert_eq!(after["result"]["status"], "cancelled");
        assert_eq!(after["result"]["reason"], "talent_scope_changed");
        assert_eq!(after["active_group"], 1);
        assert_eq!(after["build"]["tree"], 1);
        assert_eq!(
            after["build"]["selection_source"],
            "observed_existing_talents"
        );
        assert_eq!(
            engine.tick_character_development().await,
            None,
            "do not spend on the switch snapshot"
        );
        assert!(out.try_recv().is_err());

        engine
            .handle(LaneMessage::Observation(talents(Some(30), 1, &switched)))
            .await;
        let observed = engine
            .state
            .authoritative
            .capabilities
            .talent_observation
            .unwrap();
        assert_eq!(engine.tick_character_development().await, Some(true));
        let (_, _, tree, group, revision) = learn(&mut out);
        assert_eq!((tree, group), (1, 1));
        assert_eq!(revision, observed.observation_revision.get());
        assert!(revision > old_revision);
    }

    #[tokio::test]
    async fn empty_dual_spec_tab_is_not_seeded_with_fresh_character_default() {
        let groups = [vec![rank(124, 0)], Vec::new()];
        let (mut engine, mut out) = automatic_engine(talents(Some(31), 1, &groups));
        assert_eq!(engine.tick_character_development().await, None);
        assert_eq!(
            report(&engine)["next"]["reason"],
            "empty_dual_spec_group_needs_review"
        );
        assert!(out.try_recv().is_err());

        let restored = [groups[0].clone(), vec![rank(2250, 0)]];
        engine
            .handle(LaneMessage::Observation(talents(Some(30), 1, &restored)))
            .await;
        assert_eq!(engine.tick_character_development().await, Some(true));
        let (_, _, tree, group, _) = learn(&mut out);
        assert_eq!((tree, group), (1, 1));
    }
    #[tokio::test]
    async fn reset_single_spec_waits_for_new_observed_specialization_not_old_default() {
        let (mut engine, mut out) = automatic_engine(talents(Some(30), 0, &[vec![rank(124, 0)]]));
        assert_eq!(engine.tick_character_development().await, Some(true));
        let (_, _, tree, _, _) = learn(&mut out);
        assert_eq!(tree, 0);

        let empty = [Vec::new()];
        for _ in 0..2 {
            engine
                .handle(LaneMessage::Observation(talents(Some(31), 0, &empty)))
                .await;
            assert_eq!(engine.tick_character_development().await, None);
            assert_eq!(
                report(&engine)["next"]["reason"],
                "emptied_build_needs_review"
            );
            assert!(out.try_recv().is_err());
        }
        engine
            .handle(LaneMessage::Observation(talents(
                Some(30),
                0,
                &[vec![rank(2250, 0)]],
            )))
            .await;
        assert_eq!(engine.tick_character_development().await, Some(true));
        let (_, _, tree, group, _) = learn(&mut out);
        assert_eq!((tree, group), (1, 0));
    }
}
