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
            let next = step(position, maximum)
                .unwrap_or_else(|error| {
                    panic!("movement {} prefix rejected: {error:?}", case.movement)
                })
                .expect("recorded prefix is not an arrival")
                .next;
            assert!(next.is_finite() && next.distance(position.point) <= maximum + 0.001);
        }
        for maximum in case.rejected_limits {
            assert_eq!(
                step(case.blocked, maximum).unwrap_err(),
                NavigationError::FloorDiscontinuity,
                "movement {} must reject the floor switch",
                case.movement
            );
        }
    }
}
