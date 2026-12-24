//! Replay of two recorded ground approaches, using local collision data only.

use serde::Deserialize;
use std::path::PathBuf;
use wow_domain::{Vec3, WorldPosition};
use wow_navigation::{LocomotionMode, MovementController, NavigationError, TerrainSampler};

#[derive(Deserialize)]
struct Approach {
    movement: u32,
    start: WorldPosition,
    blocked: WorldPosition,
    plan_target: Vec3,
    destination: Vec3,
    straightness: f32,
    range: f32,
    arrival_3d: bool,
    frames: Vec<[f32; 4]>,
    rejected_limits: Vec<f32>,
}

#[test]
#[ignore = "requires local WOW_TEST_DATA maps and mmaps"]
fn recorded_two_ground_approaches_reject_unsafe_surface_switches() {
    let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").expect("set WOW_TEST_DATA"));
    let terrain = TerrainSampler::new(root.join("maps")).unwrap();
    let cases: Vec<Approach> =
        serde_json::from_str(include_str!("fixtures/c6c8f65_floor_approaches.json")).unwrap();
    assert_eq!(
        cases
            .iter()
            .map(|case| case.rejected_limits.len())
            .sum::<usize>(),
        6
    );
    for case in cases {
        let controller =
            MovementController::new_with_mmaps(terrain.clone(), root.join("mmaps")).unwrap();
        let plan = controller
            .plan_route_cancellable_with_straightness(
                case.start,
                case.plan_target,
                case.straightness,
                &|| false,
            )
            .expect("original route can be planned");
        controller.install_route(plan, case.start.point);
        let step = |position: WorldPosition, maximum| {
            controller
                .clone()
                .with_maximum_step(maximum)
                .next_step_with_3d_arrival(
                    position,
                    case.destination,
                    case.range,
                    LocomotionMode::Ground,
                    case.arrival_3d,
                )
        };
        for [x, y, z, maximum] in case.frames {
            let position = WorldPosition {
                point: Vec3::new(x, y, z),
                ..case.start
            };
            let result = step(position, maximum);
            if case.movement == 8
                && [
                    Vec3::new(1987.7947, 1582.1227, 81.70804),
                    Vec3::new(1987.1433, 1582.3076, 81.80471),
                ]
                .iter()
                .any(|known| known.distance(position.point) < 0.01)
            {
                match result {
                    Ok(Some(shortened)) => {
                        assert!(shortened.next.distance(position.point) <= maximum * 0.6 + 0.001);
                        let evidence = controller.geometry_snapshot().unwrap();
                        assert_eq!(evidence["shortened_for_static_obstruction"], true);
                        assert_eq!(evidence["static_clearance"], "clear");
                    }
                    Err(NavigationError::LocalGeometryBlocked) => {
                        let evidence = controller.geometry_snapshot().unwrap();
                        assert_eq!(evidence["static_clearance"], "blocked");
                        assert_eq!(
                            evidence["static_blocker"],
                            "Duskwoodabandoned_Human_Farm.wmo.vmo"
                        );
                    }
                    other => panic!(
                        "expected verified shorter approach or static obstruction, got {other:?}"
                    ),
                }
                continue;
            }
            if case.movement == 9
                && position
                    .point
                    .distance(Vec3::new(1986.4653, 1582.5001, 81.72935))
                    < 0.01
            {
                // Missing connected support still rejects this exact frame;
                // contact resampling detects it before the old delta check.
                assert_eq!(result.unwrap_err(), NavigationError::LocalGeometryBlocked);
                let evidence = controller.geometry_snapshot().unwrap();
                assert_eq!(evidence["assessment"], "blocked");
                assert_eq!(evidence["static_clearance"], "unknown");
                continue;
            }
            let next = result
                .unwrap_or_else(|error| {
                    panic!(
                        "movement {} prefix at {position:?} rejected: {error:?}; geometry {:?}",
                        case.movement,
                        controller.geometry_snapshot()
                    )
                })
                .expect("recorded prefix is not an arrival")
                .next;
            assert!(next.is_finite() && next.distance(position.point) <= maximum + 0.001);
        }
        for maximum in case.rejected_limits {
            // Re-sampling the shortened routed step finds missing ground
            // before the old large vertical-delta test. The floor switch
            // remains rejected at all six recorded step limits.
            let error = step(case.blocked, maximum).unwrap_err();
            let evidence = controller.geometry_snapshot().unwrap();
            match error {
                NavigationError::LocalGeometryBlocked => {
                    assert_eq!(evidence["assessment"], "blocked")
                }
                NavigationError::FloorDiscontinuity => {
                    assert_eq!(evidence["assessment"], "floor_discontinuity")
                }
                other => panic!("unexpected floor-switch rejection: {other:?} {evidence:?}"),
            }
            assert_eq!(evidence["static_clearance"], "unknown");
        }
    }
}
