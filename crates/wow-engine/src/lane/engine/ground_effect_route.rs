//! Actual static/dynamic environmental observations share the existing
//! grounded movement checks. Temporary effects are not permanent path failures.
use super::*;
use wow_navigation::LocomotionMode;
use wow_policy::risk::ground_effects::{
    GroundEffectRisk, GroundEffects, observed_hostile_ground_effects_from_state,
};

const EFFECT_ROUTE_RETRY: Duration = Duration::from_secs(2);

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
            effects.allows_ground_route(from, points, self.escaping)
        })
    }

    pub(super) fn allows_step(&self, from: WorldPosition, next: Vec3) -> bool {
        self.allowed(from, |effects| {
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
            environmental_escape: self.owns_environmental_escape(movement),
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

    /// Another area's activation is temporary. Preserve the owned goal and
    /// normal total movement deadline, and use a short backoff instead of
    /// treating the target as unreachable or churning the same path.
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
            // Existing escape exit backoff chooses another grounded candidate.
            self.release_failed_route(&movement);
            self.waiting("hostile ground effect blocks this exit; reassessing safe escape".into());
        } else {
            movement.reset_route_progress();
            movement.retry.ground_effect_retry_at = Some(Instant::now() + EFFECT_ROUTE_RETRY);
            self.pending_movement = Some(movement);
            self.waiting(
                "temporary hostile ground effect blocks the route; waiting before replanning"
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
        assert!(retained.retry.ground_effect_retry_at.unwrap() > Instant::now());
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
    fn confirmed_environmental_escape_cannot_rely_on_stale_area_evidence() {
        let (engine, _) = hazard_engine(Millis::wall_clock_now().0.saturating_sub(31_000));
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
        assert!(
            ordinary.allows_step(pos(5.), pos(6.).point),
            "unknown alone does not establish a hostile area"
        );
        assert!(!wow_navigation::NavigationError::ObservedGroundEffect.is_path_failure());
    }
}
