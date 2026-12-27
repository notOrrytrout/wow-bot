//! Retain bounded combat choices and cast evidence separately from transport.
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use wow_domain::{ActionId, EntityId, time::Millis};
use wow_policy::combat::selector::{CombatAction, rotation_evidence_with_next_swing_guard};
use wow_state::{AuthoritativeState, ProtocolObservation, Snapshot, totems::TotemSlot};

/// Use only confirmed slot events still within their observed duration.
pub(super) fn observed_totems(state: &AuthoritativeState, now: Millis) -> Option<Value> {
    if !state.session.in_world || state.capabilities.class_id != Some(7) {
        return None;
    }
    let slot = |slot| state.totems.observed_active_at(slot, now);
    let confirmed_vacant = [
        ("fire", TotemSlot::Fire),
        ("earth", TotemSlot::Earth),
        ("water", TotemSlot::Water),
        ("air", TotemSlot::Air),
    ]
    .into_iter()
    .filter_map(|(name, slot)| state.totems.vacant_revision_at(slot, now).map(|_| name))
    .collect::<Vec<_>>();
    Some(json!({
        "source": "server_totem_created",
        "last_confirmed_vacant": confirmed_vacant,
        "fire": slot(TotemSlot::Fire),
        "earth": slot(TotemSlot::Earth),
        "water": slot(TotemSlot::Water),
        "air": slot(TotemSlot::Air),
    }))
}

const CAST_EVIDENCE_WINDOW: Duration = Duration::from_secs(15);
/// Preserve the old bounded retry window only for an unanswered ordinary
/// cast, not all actions against the same target.
pub(super) const RECOVERY_CAST_RESPONSE_WAIT: Duration = Duration::from_millis(2750);

pub(super) fn within_cast_evidence_window(sent: Instant, now: Instant) -> bool {
    now.saturating_duration_since(sent) <= CAST_EVIDENCE_WINDOW
}

#[derive(Clone, Copy)]
pub(super) enum FailureTarget {
    /// The ordinary diagnostics accept a server failure without a target.
    UnspecifiedAllowed,
    /// Queue guards must not rearm on an unscoped failure.
    RequireRequested,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ObservedCast {
    Finished,
    Failed(u8),
}

/// Match only evidence common to all cast trackers. Each caller owns its
/// scope and policy for whether an outcome ends a pending action.
pub(super) fn matching_cast_observation(
    observation: &ProtocolObservation,
    expected_caster: Option<EntityId>,
    expected_spell: u32,
    requested_target: Option<EntityId>,
    failure_target: FailureTarget,
) -> Option<ObservedCast> {
    match observation {
        ProtocolObservation::CastFinished { caster, spell }
            if expected_caster == Some(*caster) && *spell == expected_spell =>
        {
            Some(ObservedCast::Finished)
        }
        ProtocolObservation::CastFailed {
            spell,
            reason,
            target,
        } if *spell == expected_spell
            && match (target, failure_target) {
                (Some(target), _) => Some(*target) == requested_target,
                (None, FailureTarget::UnspecifiedAllowed) => true,
                (None, FailureTarget::RequireRequested) => false,
            } =>
        {
            Some(ObservedCast::Failed(*reason))
        }
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct CombatEvidence {
    pub rotation: Option<Value>,
    pub target: Option<EntityId>,
    pub last_result: Option<Value>,
    pending: Option<PendingCast>,
}

struct PendingCast {
    id: ActionId,
    spell: u32,
    target: Option<EntityId>,
    sent_at: Instant,
    sent_unix_ms: u64,
    scope: Option<super::EconomicReceiptContext>,
}

impl CombatEvidence {
    pub fn record_selection(
        &mut self,
        snapshot: &Snapshot,
        target: EntityId,
        decision: &Result<CombatAction, &'static str>,
        next_swing_blocked: bool,
    ) {
        let mut value = json!(rotation_evidence_with_next_swing_guard(
            snapshot,
            target,
            decision,
            next_swing_blocked
        ));
        value["observed_unix_ms"] = json!(Millis::wall_clock_now().0);
        value["state_revision"] = json!(snapshot.state.revision);
        self.rotation = Some(value);
        self.target = Some(target);
    }

    pub fn record_cast(
        &mut self,
        id: ActionId,
        spell: u32,
        target: Option<EntityId>,
        now: Instant,
    ) {
        self.pending = Some(PendingCast {
            id,
            spell,
            target,
            sent_at: now,
            sent_unix_ms: Millis::wall_clock_now().0,
            scope: None,
        });
    }

    pub(super) fn record_owned_cast(
        &mut self,
        id: ActionId,
        spell: u32,
        target: Option<EntityId>,
        now: Instant,
        scope: super::EconomicReceiptContext,
    ) {
        self.record_cast(id, spell, target, now);
        if let Some(pending) = self.pending.as_mut() {
            pending.scope = Some(scope);
        }
    }

    /// Only a known noninstant cast awaiting its actual response can occupy
    /// ordinary movement before the server has reported CastStarted.
    pub(super) fn awaiting_noninstant_movement(
        &self,
        lane: &super::LaneState,
        now: Instant,
        wall: u64,
    ) -> bool {
        self.pending.as_ref().is_some_and(|pending| {
            pending.scope.is_some_and(|scope| scope.matches(lane))
                && self.awaiting_recovery_cast_response(now)
                && wow_policy::combat::spells::metadata(pending.spell)
                    .and_then(|metadata| metadata.cast_time_ms)
                    .is_some_and(|ms| ms > 0)
                && lane
                    .authoritative
                    .session
                    .character_guid
                    .map(EntityId)
                    .and_then(|player| lane.authoritative.active_casts.get(&player))
                    .is_none_or(|active| {
                        active.spell != pending.spell
                            || active.started_at_ms < pending.sent_unix_ms
                            || active.ends_at_ms > wall
                    })
        })
    }

    pub(super) fn reject_transport(&mut self, action: ActionId) {
        if self.pending.as_ref().is_some_and(|p| p.id == action) {
            self.pending = None;
        }
    }

    pub(super) fn awaiting_recovery_cast_response(&self, now: Instant) -> bool {
        self.pending.as_ref().is_some_and(|cast| {
            now.saturating_duration_since(cast.sent_at) < RECOVERY_CAST_RESPONSE_WAIT
        })
    }

    /// The active cast packet has no target. Correlate only the bounded
    /// current player request, not the last rotation or a diagnostic string.
    pub(super) fn settling_target(
        &self,
        state: &AuthoritativeState,
        now: Instant,
        wall_ms: u64,
    ) -> Option<EntityId> {
        let pending = self.pending.as_ref()?;
        let player = state.session.character_guid.map(EntityId)?;
        if !within_cast_evidence_window(pending.sent_at, now) {
            return None;
        }
        if let Some(active) = state.active_casts.get(&player) {
            let matches_request =
                active.spell == pending.spell && active.started_at_ms >= pending.sent_unix_ms;
            if active.ends_at_ms > wall_ms {
                return matches_request.then_some(pending.target).flatten();
            }
            // The observed end is the bound; don't add a post-cast wait.
            if matches_request {
                return None;
            }
        }
        self.awaiting_recovery_cast_response(now)
            .then_some(pending.target)
            .flatten()
    }

    #[cfg(test)]
    pub(super) fn expire_recovery_cast_response_for_test(&mut self) {
        if let Some(cast) = self.pending.as_mut() {
            cast.sent_at = Instant::now() - RECOVERY_CAST_RESPONSE_WAIT;
        }
    }

    pub fn clear_pending(&mut self) {
        self.pending = None;
    }

    pub fn pending(&self, now: Instant) -> Option<Value> {
        let p = self.pending.as_ref()?;
        let status = if within_cast_evidence_window(p.sent_at, now) {
            "queued_to_proxy"
        } else {
            "confirmation_not_observed"
        };
        Some(
            json!({"action_id":p.id,"spell":p.spell,"target":p.target,"status":status,"unix_ms":p.sent_unix_ms}),
        )
    }

    pub(super) fn exact_failed_action(
        &self,
        observation: &ProtocolObservation,
        action: ActionId,
        now: Instant,
    ) -> Option<u8> {
        let pending = self.pending.as_ref()?;
        if pending.id != action
            || pending.target.is_none()
            || !within_cast_evidence_window(pending.sent_at, now)
        {
            return None;
        }
        match matching_cast_observation(
            observation,
            None,
            pending.spell,
            pending.target,
            FailureTarget::RequireRequested,
        ) {
            Some(ObservedCast::Failed(reason)) => Some(reason),
            _ => None,
        }
    }

    /// A targetless server failure can use the existing pending request's
    /// target only when its spell and bounded observation window match.
    pub(super) fn correlated_failure_target(
        &self,
        observation: &ProtocolObservation,
        now: Instant,
    ) -> Option<EntityId> {
        let pending = self.pending.as_ref()?;
        if let ProtocolObservation::CastFailed {
            spell,
            target: None,
            ..
        } = observation
            && *spell == pending.spell
            && within_cast_evidence_window(pending.sent_at, now)
        {
            return pending.target;
        }
        None
    }

    /// A server rejection closes only the active local cast that belongs to
    /// the matching queued request. A failure without a target is insufficient
    /// to retire observed active-cast state; its observed end remains bounded.
    pub(super) fn rejected_active_cast(
        &self,
        state: &AuthoritativeState,
        observation: &ProtocolObservation,
        now: Instant,
    ) -> Option<(EntityId, u32)> {
        let pending = self.pending.as_ref()?;
        let caster = state.session.character_guid.map(EntityId)?;
        let active = state.active_casts.get(&caster)?;
        if !within_cast_evidence_window(pending.sent_at, now)
            || active.spell != pending.spell
            || active.started_at_ms < pending.sent_unix_ms
            || !matches!(
                matching_cast_observation(
                    observation,
                    Some(caster),
                    pending.spell,
                    pending.target,
                    FailureTarget::RequireRequested,
                ),
                Some(ObservedCast::Failed(_))
            )
        {
            return None;
        }
        Some((caster, active.spell))
    }

    pub fn observe(
        &mut self,
        observation: &ProtocolObservation,
        player: Option<EntityId>,
        now: Instant,
    ) {
        let Some(p) = self.pending.as_ref() else {
            return;
        };
        if !within_cast_evidence_window(p.sent_at, now) {
            return;
        }
        let (status, reason) = match matching_cast_observation(
            observation,
            player,
            p.spell,
            p.target,
            FailureTarget::UnspecifiedAllowed,
        ) {
            Some(ObservedCast::Finished) => ("server_finished", None),
            Some(ObservedCast::Failed(reason)) => ("server_rejected", Some(reason)),
            None => return,
        };
        self.last_result = Some(json!({
            "action_id":p.id,"spell":p.spell,"target":p.target,"status":status,
            "reason":reason,"unix_ms":Millis::wall_clock_now().0,
            "correlation":"same_spell_on_current_player_after_proxy_queue",
        }));
        self.pending = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settling_corpse_target_is_exact_and_bounded_by_response_or_observed_end() {
        let target = EntityId(2);
        let player = EntityId(1);
        let now = Instant::now();
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        let mut evidence = CombatEvidence::default();
        evidence.record_cast(ActionId(1), 133, Some(target), now);
        let sent = evidence.pending.as_ref().unwrap().sent_unix_ms;
        assert_eq!(evidence.settling_target(&state, now, sent), Some(target));
        assert_eq!(
            evidence.settling_target(&state, now + RECOVERY_CAST_RESPONSE_WAIT, sent + 2750),
            None
        );
        state.active_casts.insert(
            player,
            wow_state::ActiveCastState {
                spell: 133,
                started_at_ms: sent,
                ends_at_ms: sent + 4000,
            },
        );
        assert_eq!(
            evidence.settling_target(&state, now + Duration::from_secs(3), sent + 3000),
            Some(target)
        );
        assert_eq!(
            evidence.settling_target(&state, now + Duration::from_secs(1), sent + 4000),
            None,
            "observed end must not add a response delay"
        );
        state.active_casts.get_mut(&player).unwrap().spell = 143;
        assert_eq!(evidence.settling_target(&state, now, sent), None);
        state.active_casts.get_mut(&player).unwrap().spell = 133;
        state.active_casts.get_mut(&player).unwrap().started_at_ms = sent.saturating_sub(1);
        assert_eq!(evidence.settling_target(&state, now, sent), None);
        state.active_casts.get_mut(&player).unwrap().started_at_ms = sent;
        assert_eq!(
            evidence.settling_target(
                &state,
                now + CAST_EVIDENCE_WINDOW + Duration::from_millis(1),
                sent + 1000
            ),
            None
        );
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: player,
                spell: 133,
            },
            Some(player),
            now,
        );
        assert_eq!(evidence.settling_target(&state, now, sent), None);
    }

    #[test]
    fn recovery_cast_wait_is_bounded_and_released_by_matching_server_result() {
        let now = Instant::now();
        let player = EntityId(1);
        let target = EntityId(2);
        let mut evidence = CombatEvidence::default();
        evidence.record_cast(ActionId(1), 133, Some(target), now);
        assert!(evidence.awaiting_recovery_cast_response(now + Duration::from_millis(250)));
        assert!(!evidence.awaiting_recovery_cast_response(now + RECOVERY_CAST_RESPONSE_WAIT));
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: target,
                spell: 133,
            },
            Some(player),
            now + Duration::from_millis(500),
        );
        assert!(evidence.awaiting_recovery_cast_response(now + Duration::from_millis(500)));
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: player,
                spell: 133,
            },
            Some(player),
            now + Duration::from_millis(600),
        );
        assert!(!evidence.awaiting_recovery_cast_response(now + Duration::from_millis(600)));
    }

    #[test]
    fn active_cast_rejection_requires_matching_player_request_spell_target_and_time() {
        let now = Instant::now();
        let player = EntityId(1);
        let victim = EntityId(2);
        let mut evidence = CombatEvidence::default();
        evidence.record_cast(ActionId(1), 133, Some(victim), now);
        let sent = evidence.pending.as_ref().unwrap().sent_unix_ms;
        let mut state = AuthoritativeState::default();
        state.session.character_guid = Some(player.0);
        state.active_casts.insert(
            player,
            wow_state::ActiveCastState {
                spell: 133,
                started_at_ms: sent,
                ends_at_ms: sent + 1500,
            },
        );
        let fail = |spell, target| ProtocolObservation::CastFailed {
            spell,
            reason: 40,
            target,
        };
        assert_eq!(
            evidence.rejected_active_cast(&state, &fail(133, Some(victim)), now),
            Some((player, 133))
        );
        assert_eq!(
            evidence.rejected_active_cast(&state, &fail(133, Some(EntityId(3))), now),
            None
        );
        assert_eq!(
            evidence.rejected_active_cast(&state, &fail(133, None), now),
            None
        );
        assert_eq!(
            evidence.rejected_active_cast(&state, &fail(143, Some(victim)), now),
            None
        );
        assert_eq!(
            evidence.rejected_active_cast(
                &state,
                &fail(133, Some(victim)),
                now + CAST_EVIDENCE_WINDOW + Duration::from_millis(1)
            ),
            None
        );
        state.active_casts.get_mut(&player).unwrap().started_at_ms = sent.saturating_sub(1);
        assert_eq!(
            evidence.rejected_active_cast(&state, &fail(133, Some(victim)), now),
            None
        );
        state.active_casts.get_mut(&player).unwrap().started_at_ms = sent;
        state.active_casts.get_mut(&player).unwrap().spell = 686;
        assert_eq!(
            evidence.rejected_active_cast(&state, &fail(133, Some(victim)), now),
            None
        );
    }

    #[test]
    fn retained_totems_show_only_current_creation_evidence() {
        use wow_state::{reduce, totems::OwnedTotem};
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(7);
        let before = observed_totems(&state, Millis(100)).unwrap();
        assert!(before["fire"].is_null());
        assert_eq!(before["last_confirmed_vacant"], json!([]));
        reduce(
            &mut state,
            ProtocolObservation::OwnedTotemCreated {
                owner: EntityId(1),
                totem: OwnedTotem {
                    slot: TotemSlot::Fire,
                    guid: EntityId(2),
                    spell: 3599,
                    observed_at: Millis(100),
                    expires_at: Millis(200),
                },
            },
        );
        assert_eq!(
            observed_totems(&state, Millis(199)).unwrap()["fire"]["spell"],
            3599
        );
        let expired = observed_totems(&state, Millis(200)).unwrap();
        assert!(expired["fire"].is_null());
        assert_eq!(expired["last_confirmed_vacant"], json!(["fire"]));
        state.session.in_world = false;
        assert!(observed_totems(&state, Millis(199)).is_none());
    }

    #[test]
    fn shared_cast_matching_preserves_strict_and_lenient_failure_target_policies() {
        let caster = EntityId(1);
        let victim = EntityId(2);
        let failure = |spell, target| ProtocolObservation::CastFailed {
            spell,
            reason: 7,
            target,
        };
        let correlate = |observation, policy| {
            matching_cast_observation(&observation, Some(caster), 78, Some(victim), policy)
        };
        for policy in [
            FailureTarget::RequireRequested,
            FailureTarget::UnspecifiedAllowed,
        ] {
            assert_eq!(
                correlate(failure(78, Some(victim)), policy),
                Some(ObservedCast::Failed(7))
            );
            assert_eq!(correlate(failure(78, Some(caster)), policy), None);
            assert_eq!(correlate(failure(284, Some(victim)), policy), None);
        }
        assert_eq!(
            correlate(failure(78, None), FailureTarget::RequireRequested),
            None
        );
        assert_eq!(
            correlate(failure(78, None), FailureTarget::UnspecifiedAllowed),
            Some(ObservedCast::Failed(7))
        );
        let now = Instant::now();
        assert!(within_cast_evidence_window(now, now + CAST_EVIDENCE_WINDOW));
        assert!(!within_cast_evidence_window(
            now,
            now + CAST_EVIDENCE_WINDOW + Duration::from_millis(1)
        ));
    }

    #[test]
    fn unrelated_casts_or_manual_takeovers_do_not_confirm_queued_combat() {
        let now = Instant::now();
        let player = EntityId(1);
        let mut evidence = CombatEvidence::default();
        evidence.record_cast(ActionId(1), 78, Some(EntityId(2)), now);
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: EntityId(2),
                spell: 78,
            },
            Some(player),
            now,
        );
        assert!(evidence.last_result.is_none());
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: player,
                spell: 78,
            },
            Some(player),
            now,
        );
        assert_eq!(
            evidence.last_result.as_ref().unwrap()["status"],
            "server_finished"
        );
        evidence.record_cast(ActionId(2), 78, Some(EntityId(2)), now);
        evidence.clear_pending();
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: player,
                spell: 78,
            },
            Some(player),
            now,
        );
        assert_eq!(evidence.last_result.as_ref().unwrap()["action_id"], 1);
    }
}
