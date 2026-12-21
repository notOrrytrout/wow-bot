use super::*;
use wow_navigation::{MovementController, NavigationError, PlannedRoute};
use wow_policy::risk::routing::route_avoids_threats;

// Larger than the close-pull distances observed before escape. Do not
// approach existing nearby hostiles substantially closer on a detour.
const CLEARANCE: f32 = 22.0;
const APPROACH_ALLOWANCE: f32 = 0.0;
const FLANK_OFFSETS: [f32; 4] = [-48., 48., -64., 64.];
const MAX_REMEMBERED_THREATS: usize = 4;

pub(super) struct TurnInSearchFailure {
    pub(super) origin: WorldPosition,
    // Consumed before queuing. Failure of the whole batch must not replay the
    // original route or replenish the alternate from the same approach.
    pub(super) alternate: Option<Vec<Vec3>>,
}

pub(super) fn remembered_danger(
    encounter: &wow_policy::combat::survival::Encounter,
) -> Option<Vec<Vec3>> {
    let positions = encounter
        .attackers
        .iter()
        .filter_map(|threat| threat.position.filter(|point| point.is_finite()))
        .take(MAX_REMEMBERED_THREATS)
        .collect::<Vec<_>>();
    (!positions.is_empty()).then_some(positions)
}

impl LaneEngine {
    pub(super) fn turn_in_danger(&self, remembered: &[Vec3], map: u32) -> Vec<Vec3> {
        remembered
            .iter()
            .copied()
            .chain(
                self.state
                    .authoritative
                    .entities
                    .0
                    .values()
                    .filter(|entity| {
                        entity.kind == wow_state::entities::EntityKind::Unit
                            && entity.hostile
                            && !entity.is_dead()
                    })
                    .filter_map(|entity| {
                        entity
                            .position
                            .filter(|p| p.map == map && p.point.is_finite())
                            .map(|p| p.point)
                    }),
            )
            .collect()
    }
}

pub(super) fn route_is_clear(start: Vec3, points: &[Vec3], danger: &[Vec3]) -> bool {
    route_avoids_threats(start, points, danger, CLEARANCE, APPROACH_ALLOWANCE)
}

pub(super) fn plan_alternate(
    controller: &MovementController,
    start: WorldPosition,
    destination: Vec3,
    remembered: &[Vec3],
    danger: &[Vec3],
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<PlannedRoute, NavigationError> {
    let Some(anchor) = remembered.first() else {
        return Err(NavigationError::RetryExhausted);
    };
    let dx = destination.x - start.point.x;
    let dy = destination.y - start.point.y;
    let span = dx.hypot(dy);
    if !span.is_finite() || span < 1.0 {
        return Err(NavigationError::InvalidCoordinate);
    }
    let started_at = Instant::now();
    let cancelled = || cancelled() || started_at.elapsed() >= ROUTE_PLAN_DEADLINE;
    for offset in FLANK_OFFSETS {
        if cancelled() {
            return Err(NavigationError::RoutePlanningCancelled);
        }
        let waypoint = Vec3::new(
            anchor.x - dy * offset / span,
            anchor.y + dx * offset / span,
            anchor.z,
        );
        if let Ok(plan) = controller.plan_ground_route_via(start, waypoint, destination, &cancelled)
            && plan
                .points()
                .last()
                .is_some_and(|end| turn_in_search_arrived(*end, destination))
            && route_is_clear(start.point, plan.points(), danger)
        {
            return Ok(plan);
        }
    }
    Err(NavigationError::RetryExhausted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires WOW_TEST_DATA with local maps and mmaps"]
    async fn quest_2160_escape_tries_a_clear_joined_route_to_the_original_hint() {
        let data = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = MovementController::new_with_mmaps(
            wow_navigation::TerrainSampler::new(data.join("maps")).unwrap(),
            data.join("mmaps"),
        )
        .unwrap();
        let start = WorldPosition {
            map: 0,
            point: Vec3::new(-5701.93, -204.06, 361.226),
            ..Default::default()
        };
        let danger = [
            Vec3::new(-5669.40, -256.37, 368.06),
            Vec3::new(-5679.29, -270.96, 366.40),
        ];
        let quest = 2160;
        let destination =
            wow_policy::questing::static_hints::nearest_turn_in(quest, start.map, start.point)
                .unwrap();
        let direct = controller
            .plan_route_cancellable(start, destination, &|| false)
            .unwrap();
        assert!(!route_is_clear(start.point, direct.points(), &danger));
        let plan = plan_alternate(
            &controller,
            start,
            destination,
            &danger[..1],
            &danger,
            &|| false,
        )
        .expect("the replay has a joined route clear of both recorded hostiles");
        assert!(route_is_clear(start.point, plan.points(), &danger));
        assert!(turn_in_search_arrived(
            *plan.points().last().unwrap(),
            destination
        ));
        for point in [
            Vec3::new(-5700.172, -200.7652, 362.05566), // stopped in the woods
            Vec3::new(-5701.249, -226.42513, 363.27512), // recorded retreat endpoint
        ] {
            let after_escape = WorldPosition { point, ..start };
            let plan = plan_alternate(
                &controller,
                after_escape,
                destination,
                &danger[..1],
                &danger,
                &|| false,
            )
            .expect("the joined route remains available after fleeing");
            assert!(route_is_clear(after_escape.point, plan.points(), &danger));
            assert!(turn_in_search_arrived(
                *plan.points().last().unwrap(),
                destination
            ));
        }
        assert!(matches!(
            plan_alternate(&controller, start, destination, &danger, &danger, &|| true),
            Err(NavigationError::RoutePlanningCancelled)
        ));
        let blocked_destination = [danger[0], danger[1], destination];
        assert!(matches!(
            plan_alternate(
                &controller,
                start,
                destination,
                &danger,
                &blocked_destination,
                &|| false
            ),
            Err(NavigationError::RetryExhausted)
        ));

        use wow_state::entities::{EntityKind, EntityState};
        let parked = WorldPosition {
            point: Vec3::new(-5700.172, -200.7652, 362.05566),
            ..start
        };
        let player = EntityId(3159);
        let attacker = EntityId(9);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.capabilities.class_id = Some(1);
        state.position.player = Some(parked);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                position: Some(parked),
                level: Some(4),
                health: Some((198, 198)),
                ..Default::default()
            },
        );
        state.quests.active.insert(
            quest,
            wow_state::quests::QuestProgress {
                complete: true,
                ..Default::default()
            },
        );
        let (engine, _proxy) =
            super::super::tests::test_engine(Mission::quest(MissionId(1)), state);
        let mut engine = engine.with_movement_controller(controller);
        assert!(
            engine.turn_in_search_failures.is_empty(),
            "new worker has no remembered danger"
        );
        assert!(engine.tick_complete_quest(quest).await);
        let direct = engine.pending_movement.as_mut().unwrap();
        assert!(direct.turn_in_danger.is_none());
        direct.lifecycle.first_dispatched_position = Some(parked.point);
        let at_aggro = WorldPosition {
            point: Vec3::new(-5689.003, -255.98927, 363.27515),
            ..parked
        };
        engine.state.authoritative.position.player = Some(at_aggro);
        engine.state.authoritative.entities.0.insert(
            attacker,
            EntityState {
                id: attacker,
                entry: 1134,
                kind: EntityKind::Unit,
                target: Some(player),
                hostile: true,
                position: Some(WorldPosition {
                    point: danger[0],
                    ..parked
                }),
                health: Some((100, 100)),
                level: Some(8),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_safety(&snapshot).await);
        assert!(
            engine
                .pending_movement
                .as_ref()
                .is_some_and(|moving| moving.purpose == MovementPurpose::Escape)
        );
        assert_eq!(
            engine.turn_in_search_failures[&quest].alternate.as_deref(),
            Some(&danger[..1])
        );

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&attacker)
            .unwrap()
            .target = None;
        engine.state.authoritative.position.player = Some(WorldPosition {
            point: Vec3::new(-5701.249, -226.42513, 363.27512),
            ..parked
        });
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(!engine.tick_safety(&snapshot).await);
        assert_eq!(engine.fallback_quest_turn_in(Instant::now()), Some(quest));
        assert!(engine.tick_complete_quest(quest).await);
        let movement = engine.pending_movement.as_ref().unwrap();
        assert_eq!(movement.destination.point, destination);
        assert_eq!(movement.turn_in_danger.as_deref(), Some(&danger[..1]));
        assert_eq!(engine.fallback_quest_turn_in(Instant::now()), None);
    }
}
