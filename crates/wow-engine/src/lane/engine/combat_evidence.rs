//! Retain bounded combat choices and cast evidence separately from transport.
use serde_json::{Value, json};
#[cfg(test)]
use std::time::Duration;
use std::{collections::BTreeMap, time::Instant};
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

// Transitional caller constant: remove when parent/loot test fixtures and
// their scheduler gate migrate. Not used by this tracker.
#[cfg(test)]
pub(super) const RECOVERY_CAST_RESPONSE_WAIT: Duration = Duration::from_millis(2750);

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
    pending: BTreeMap<u32, PendingCast>,
}

struct PendingCast {
    id: ActionId,
    spell: u32,
    target: Option<EntityId>,
    sent_unix_ms: u64,
    accepted: bool,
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
        _now: Instant,
    ) {
        self.pending.entry(spell).or_insert(PendingCast {
            id,
            spell,
            target,
            sent_unix_ms: Millis::wall_clock_now().0,
            accepted: false,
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
        if let Some(pending) = self.pending.get_mut(&spell).filter(|p| p.id == id) {
            pending.scope = Some(scope);
        }
    }

    /// Untargeted cast completion cannot distinguish multiple requests for one
    /// spell. Keep the exact outstanding request; other spells remain eligible.
    pub(super) fn blocks_spell(&self, spell: u32) -> bool {
        self.pending.contains_key(&spell)
    }

    pub(super) fn transport_result(&mut self, action: ActionId, accepted: bool) {
        self.pending.retain(|_, p| {
            if p.id != action {
                return true;
            }
            if accepted {
                p.accepted = true;
            }
            p.accepted || accepted
        });
    }

    /// The active cast packet has no target. Match only the current player's
    /// reported active cast, not a queued but unanswered request.
    pub(super) fn settling_target(
        &self,
        state: &AuthoritativeState,
        _now: Instant,
        wall_ms: u64,
    ) -> Option<EntityId> {
        let player = state.session.character_guid.map(EntityId)?;
        let active = state.active_casts.get(&player)?;
        let pending = self.pending.get(&active.spell)?;
        (pending
            .scope
            .is_none_or(|scope| scope.character == Some(player.0))
            && active.started_at_ms >= pending.sent_unix_ms
            && active.ends_at_ms > wall_ms)
            .then_some(pending.target)
            .flatten()
    }

    pub fn clear_pending(&mut self) {
        self.pending.clear();
    }

    pub fn pending(&self, _now: Instant) -> Option<Value> {
        let p = self.pending.values().max_by_key(|p| p.id.0)?;
        Some(json!({
            "action_id":p.id,"spell":p.spell,"target":p.target,
            "status":"confirmation_not_observed","unix_ms":p.sent_unix_ms,
            "pending_spell_count":self.pending.len(),
        }))
    }

    pub(super) fn exact_failed_action(
        &self,
        observation: &ProtocolObservation,
        action: ActionId,
        _now: Instant,
    ) -> Option<u8> {
        let pending = self.pending.values().find(|p| p.id == action)?;
        pending.target?;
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

    /// A targetless server failure matches only the unique pending spell in
    /// the current owned scope, not a later request for a different spell.
    pub(super) fn correlated_failure_target(
        &self,
        observation: &ProtocolObservation,
        _now: Instant,
    ) -> Option<EntityId> {
        if let ProtocolObservation::CastFailed {
            spell,
            target: None,
            ..
        } = observation
        {
            return self.pending.get(spell)?.target;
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
        _now: Instant,
    ) -> Option<(EntityId, u32)> {
        let caster = state.session.character_guid.map(EntityId)?;
        let active = state.active_casts.get(&caster)?;
        let pending = self.pending.get(&active.spell)?;
        if pending
            .scope
            .is_some_and(|scope| scope.character != Some(caster.0))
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
        _now: Instant,
    ) {
        let spell = match observation {
            ProtocolObservation::CastFinished { spell, .. }
            | ProtocolObservation::CastFailed { spell, .. } => *spell,
            _ => return,
        };
        let Some(p) = self.pending.get(&spell) else {
            return;
        };
        if p.scope
            .is_some_and(|scope| scope.character != player.map(|id| id.0))
        {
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
        self.pending.remove(&spell);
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
        let sent = evidence.pending.get(&133).unwrap().sent_unix_ms;
        assert_eq!(evidence.settling_target(&state, now, sent), None);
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
            evidence.settling_target(&state, now + Duration::from_secs(86400), sent + 1000),
            Some(target)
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
    fn unmatched_cast_defers_only_its_spell_and_releases_on_evidence() {
        let now = Instant::now();
        let player = EntityId(1);
        let target = EntityId(2);
        let mut evidence = CombatEvidence::default();
        evidence.record_cast(ActionId(1), 133, Some(target), now);
        assert!(evidence.blocks_spell(133));
        assert!(!evidence.blocks_spell(142));
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: target,
                spell: 133,
            },
            Some(player),
            now + Duration::from_millis(500),
        );
        assert!(evidence.blocks_spell(133));
        evidence.record_cast(ActionId(2), 142, Some(target), now);
        assert!(evidence.blocks_spell(142));
        evidence.observe(
            &ProtocolObservation::CastFinished {
                caster: player,
                spell: 133,
            },
            Some(player),
            now + Duration::from_millis(600),
        );
        assert!(!evidence.blocks_spell(133));
        assert!(evidence.blocks_spell(142));
    }

    #[test]
    fn active_cast_rejection_requires_matching_player_request_spell_target_and_time() {
        let now = Instant::now();
        let player = EntityId(1);
        let victim = EntityId(2);
        let mut evidence = CombatEvidence::default();
        evidence.record_cast(ActionId(1), 133, Some(victim), now);
        let sent = evidence.pending.get(&133).unwrap().sent_unix_ms;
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
                now + Duration::from_secs(86400)
            ),
            Some((player, 133))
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
