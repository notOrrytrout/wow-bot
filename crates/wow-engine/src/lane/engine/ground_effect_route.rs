//! Actual static/dynamic environmental observations share the existing
//! grounded movement checks. Temporary effects are not permanent path failures.
use super::*;
use wow_navigation::LocomotionMode;
use wow_policy::risk::ground_effects::{
    GroundEffectRisk, GroundEffects, observed_hostile_ground_effects_from_state,
};

/// One borrowed-observation risk context per movement tick, cloned only for
/// an admitted planning job; completed plans and steps get fresh contexts.
#[derive(Clone, Default)]
pub(super) struct GroundRouteRisk {
    effects: Option<GroundEffects>,
    escaping: bool,
    environmental_escape: bool,
}

impl GroundRouteRisk {
    /// Observed hostile fields can be larger than an ordinary 60-yard
    /// retreat. Cap environmental escape at the maximum observed radius plus
    /// the normal detour budget, retaining all actual threat and route checks.
    pub(super) fn escape_route_limit(&self) -> f32 {
        const ORDINARY_ESCAPE_LIMIT: f32 = 60.;
        if self.environmental_escape {
            ORDINARY_ESCAPE_LIMIT + wow_state::ground_effects::MAX_GROUND_EFFECT_RADIUS_YARDS
        } else {
            ORDINARY_ESCAPE_LIMIT
        }
    }

    pub(super) fn requires_environmental_handoff(&self, from: WorldPosition) -> bool {
        self.environmental_escape
            && !self
                .effects
                .as_ref()
                .is_some_and(|effects| effects.position_risk(from) == GroundEffectRisk::Intersects)
    }

    fn allowed(&self, from: WorldPosition, check: impl FnOnce(&GroundEffects) -> bool) -> bool {
        self.effects.as_ref().is_none_or(|effects| {
            // An owned environmental escape must not keep walking on the
            // strength of stale or unconfirmed exposure. Ordinary navigation
            // never infers hostility from unrelated unknown effects.
            !(self.environmental_escape && effects.position_risk(from) == GroundEffectRisk::Unknown)
                && check(effects)
        })
    }

    pub(super) fn allows_route(&self, from: WorldPosition, points: &[Vec3]) -> bool {
        self.allowed(from, |effects| {
            if self.environmental_escape
                && effects.position_risk(from) == GroundEffectRisk::Intersects
            {
                return effects.environmental_exit(from, points);
            }
            effects.allows_ground_route(from, points, self.escaping)
                || (self.escaping
                    && effects.position_risk(from) == GroundEffectRisk::ClearOfObserved
                    && effects.safest_checked_exit(from, [points]).is_some())
        })
    }

    /// Only a newly entered field competes for the emergency fallback.
    /// A verified direct retreat from occupied fields always wins.
    pub(super) fn crossing_cost(
        &self,
        from: WorldPosition,
        points: &[Vec3],
    ) -> Option<wow_policy::risk::ground_effects::Exposure> {
        let effects = self.effects.as_ref()?;
        if !self.escaping || effects.allows_ground_route(from, points, true) {
            return None;
        }
        effects.survivable(from, points)
    }

    /// A single survivable step never grants entry. Reprice the full
    /// cursor suffix including the proposed step on each movement tick.
    pub(super) fn allows_departure(
        &self,
        controller: Option<&wow_navigation::MovementController>,
        from: WorldPosition,
        next: Vec3,
        goal: Vec3,
        checked_exit: impl FnOnce() -> Option<Vec<Vec3>>,
    ) -> bool {
        let ordinary = self.allows_step(from, next);
        if !self.escaping {
            return ordinary;
        }
        let Some(effects) = self.effects.as_ref() else {
            return ordinary;
        };
        let Some(mut suffix) = controller.and_then(|c| c.remaining_hazard_path(from, goal)) else {
            return ordinary && effects.allows_ground_step(from, next, true);
        };
        if suffix.first() != Some(&next) {
            suffix.insert(0, next);
        }
        if effects.allows_ground_route(from, &suffix, true) {
            return ordinary
                && self.allows_route(from, &suffix)
                && (effects.exposure(from, &suffix).is_none()
                    || effects.survivable(from, &suffix).is_some());
        }
        effects
            .safest_checked_exit(from, [suffix.as_slice()])
            .is_some()
            && checked_exit().is_some_and(|steps| {
                effects
                    .safest_checked_exit(from, [steps.as_slice()])
                    .is_some()
            })
    }

    pub(super) fn allows_step(&self, from: WorldPosition, next: Vec3) -> bool {
        self.allowed(from, |effects| {
            if self.environmental_escape {
                return effects.environmental_step(from, next);
            }
            effects.allows_ground_step(from, next, self.escaping)
        })
    }
}

impl LaneEngine {
    pub(super) fn ground_route_risk(
        &self,
        movement: &PendingMovement,
        locomotion: LocomotionMode,
    ) -> GroundRouteRisk {
        GroundRouteRisk {
            effects: self.ground_effects_for_movement(locomotion),
            escaping: movement.purpose == MovementPurpose::Escape,
            environmental_escape: self.owns_mapped_environmental_escape(movement),
        }
    }

    fn ground_effects_for_movement(&self, locomotion: LocomotionMode) -> Option<GroundEffects> {
        let state = &self.state.authoritative;
        if locomotion != LocomotionMode::Ground
            || !state.session.in_world
            || state.control.mover.is_some()
            || state.transport.attached == Some(true)
            || self.player_life_status().requires_recovery()
            || !state
                .entities
                .0
                .values()
                .any(|entity| entity.ground_effect.is_some())
        {
            return None;
        }
        Some(observed_hostile_ground_effects_from_state(
            state,
            Millis::wall_clock_now().0,
        ))
    }

    /// Reject a path crossing a current hostile effect. Preserve the goal for a valid alternate.
    pub(super) async fn defer_ground_effect_route(
        &mut self,
        mut movement: PendingMovement,
        reason: &'static str,
    ) -> bool {
        self.diagnostic(
            DiagnosticStream::Navigation,
            "movement_ground_effect_rejected",
            serde_json::json!({
                "movement_id": movement.runtime.id.0,
                "destination": movement.destination,
                "purpose": format!("{:?}", movement.purpose),
                "reason": reason,
            }),
        );
        if movement.awaiting_progress || self.state.authoritative.position.moving {
            self.stop_owned_movement(&movement, reason).await;
        }
        self.cancel_route_job();
        if let Some(controller) = &self.movement_controller {
            controller.clear_route();
        }
        self.local_vision.clear();
        if movement.purpose == MovementPurpose::Escape {
            // Existing escape exit deferral chooses another grounded candidate.
            self.release_failed_route(&movement);
            self.waiting("hostile ground effect blocks this exit; reassessing safe escape".into());
        } else {
            movement.reset_route_progress();
            self.pending_movement = Some(movement);
            self.waiting(
                "hostile ground effect rejected the current route; selecting a safe alternate path"
                    .into(),
            );
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_engine;
    use super::*;
    use wow_state::{
        entities::{EntityKind, EntityState},
        ground_effects::GroundEffectObservation,
    };

    fn pos(x: f32) -> WorldPosition {
        WorldPosition {
            map: 1,
            point: Vec3::new(x, 0., 0.),
            orientation: 0.,
        }
    }

    fn hazard_engine(observed_at_ms: u64) -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(pos(0.));
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                health: Some((100, 100)),
                position: Some(pos(0.)),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(2),
            EntityState {
                id: EntityId(2),
                kind: EntityKind::Unit,
                hostile: true,
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(3),
            EntityState {
                id: EntityId(3),
                ground_effect: Some(Box::new(GroundEffectObservation {
                    caster: EntityId(2),
                    spell_id: 5740,
                    position: pos(5.),
                    radius_yards: 2.,
                    damage: None,
                    ticks: None,
                    server_cast_time_ms: Some(1),
                    observed_at_ms,
                    expires_at_ms: None,
                })),
                ..Default::default()
            },
        );
        let (mut engine, proxy) = test_engine(Mission::quest(MissionId(1)), state);
        let destination = pos(10.);
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            1.0,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        (engine, proxy)
    }

    #[test]
    fn escape_crossing_needs_a_complete_current_exit() {
        let (mut engine, _) = hazard_engine(Millis::wall_clock_now().0);
        let state = &mut engine.state.authoritative;
        state.position.run_speed_yards_per_second = Some(5.);
        state
            .entities
            .0
            .get_mut(&EntityId(3))
            .unwrap()
            .ground_effect
            .as_mut()
            .unwrap()
            .damage = Some(wow_state::ground_effects::PeriodicDamage {
            max_per_tick: 10,
            min_interval_ms: 1000,
        });
        let risk = GroundRouteRisk {
            escaping: true,
            effects: engine.ground_effects_for_movement(LocomotionMode::Ground),
            ..Default::default()
        };
        let start = pos(0.);
        let route = [pos(10.).point];
        assert!(risk.allows_route(start, &route));
        assert!(risk.crossing_cost(start, &route).is_some());
        assert!(!risk.allows_route(start, &[pos(5.).point]));
        assert!(
            !risk.allows_departure(None, pos(2.9), pos(3.1).point, route[0], || Some(
                route.to_vec()
            ))
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .health = Some((25, 100));
        let updated = GroundRouteRisk {
            effects: engine.ground_effects_for_movement(LocomotionMode::Ground),
            ..risk
        };
        assert!(!updated.allows_route(start, &route));
    }

    #[tokio::test]
    async fn ground_effect_route_crossing_is_rejected_and_original_work_retries() {
        let (mut engine, mut proxy) = hazard_engine(Millis::wall_clock_now().0);
        let mut movement = engine.pending_movement.take().unwrap();
        let risk = engine.ground_route_risk(&movement, LocomotionMode::Ground);
        assert!(
            !risk.allows_route(pos(0.), &[pos(10.).point]),
            "both endpoints can be clear while the segment crosses the hazard"
        );
        assert!(risk.allows_step(pos(0.), pos(1.).point));
        assert!(!risk.allows_step(pos(0.), pos(4.).point));
        let original_goal = movement.destination;
        let original_budget = movement.retry.operation_budget;
        movement.runtime.route = Some(wow_navigation::Route {
            points: vec![pos(0.).point, pos(10.).point],
            cost: 10.,
        });
        assert!(
            engine
                .defer_ground_effect_route(movement, "fixture_hazard")
                .await
        );
        let retained = engine.pending_movement.as_ref().unwrap();
        assert_eq!(retained.destination, original_goal);
        assert_eq!(retained.retry.operation_budget, original_budget);
        assert!(retained.runtime.route.is_none());
        assert_eq!(
            retained.retry.route_failures, 0,
            "transient hazard is not an unreachable target"
        );
        assert!(
            proxy.try_recv().is_err(),
            "no unsafe movement was dispatched"
        );
    }

    #[test]
    fn environmental_route_budget_is_bounded_without_relaxing_ordinary_escape() {
        let ordinary = GroundRouteRisk::default();
        let environmental = GroundRouteRisk {
            environmental_escape: true,
            escaping: true,
            ..Default::default()
        };
        assert_eq!(ordinary.escape_route_limit(), 60.);
        assert_eq!(environmental.escape_route_limit(), 160.);
        assert!(!combat_movement_route_is_safe(
            MovementPurpose::Escape,
            pos(0.).point,
            &[pos(100.).point],
            &[],
            ordinary.escape_route_limit()
        ));
        assert!(combat_movement_route_is_safe(
            MovementPurpose::Escape,
            pos(0.).point,
            &[pos(100.).point],
            &[],
            environmental.escape_route_limit()
        ));
        assert!(!combat_movement_route_is_safe(
            MovementPurpose::Escape,
            pos(0.).point,
            &[pos(161.).point],
            &[],
            environmental.escape_route_limit()
        ));
        assert!(
            environmental.requires_environmental_handoff(pos(0.)),
            "explicit removal allows no extra movement tick"
        );
    }

    #[test]
    fn confirmed_environmental_escape_requires_fresh_evidence_without_clearing_stale_fields() {
        let now = Millis::wall_clock_now().0;
        let (mut engine, _) = hazard_engine(now);
        let known = GroundRouteRisk {
            effects: engine.ground_effects_for_movement(LocomotionMode::Ground),
            escaping: true,
            environmental_escape: true,
        };
        assert!(known.allows_step(pos(5.), pos(6.).point));
        assert!(!known.requires_environmental_handoff(pos(5.)));

        // A stale or future-dated observation cannot establish current
        // exposure. Neither may clear a retained classified harmful field.
        for timestamp in [now.saturating_sub(31_000), now.saturating_add(60_000)] {
            engine
                .state
                .authoritative
                .entities
                .0
                .get_mut(&EntityId(3))
                .unwrap()
                .ground_effect
                .as_mut()
                .unwrap()
                .observed_at_ms = timestamp;
            let effects = engine.ground_effects_for_movement(LocomotionMode::Ground);
            let environmental = GroundRouteRisk {
                effects: effects.clone(),
                escaping: true,
                environmental_escape: true,
            };
            let ordinary = GroundRouteRisk {
                effects,
                escaping: false,
                environmental_escape: false,
            };
            assert!(!environmental.allows_step(pos(5.), pos(6.).point));
            assert!(!environmental.allows_route(pos(5.), &[pos(8.).point]));
            assert!(environmental.requires_environmental_handoff(pos(5.)));
            assert!(!ordinary.allows_step(pos(0.), pos(4.).point));
            assert!(
                ordinary.allows_step(pos(0.), pos(1.).point),
                "a stale envelope does not disqualify a separate clear route"
            );
        }
        assert!(!wow_navigation::NavigationError::ObservedGroundEffect.is_path_failure());
    }
}
