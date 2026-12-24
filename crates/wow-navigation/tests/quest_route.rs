use wow_domain::{Vec3, WorldPosition};
use wow_navigation::*;
// Offline regression for the long outdoor and tunnel route to quest 287.
#[test]
#[ignore = "requires local WotLK maps and mmaps under WOW_TEST_DATA"]
fn quest_route_rejects_near_vertical_detail_before_execution() {
    let dir =
        std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").expect("set WOW_TEST_DATA"));
    let t = TerrainSampler::new(dir.join("maps")).unwrap();
    let c = MovementController::new_with_mmaps(t.clone(), dir.join("mmaps")).unwrap();
    let p = WorldPosition {
        map: 0,
        point: Vec3::new(-6196.882, 379.0652, 391.23016),
        orientation: 0.,
    };
    let dest = Vec3::new(-5670.42, 687.54, 387.924);
    // The old sparse route contained a near-vertical detail drop. No grade-valid
    // corridor was found in the bounded alternatives. Do not execute it.
    let error = c.plan_route_cancellable(p, dest, &|| false).unwrap_err();
    assert!(
        format!("{error:?}").contains("dense connected route grade exceeds the baked agent limit")
    );
    assert!(format!("{error:?}").contains("polygon: 1264"));
}

/// Offline-only fixture for the actual exploration sphere, not the kill area.
#[test]
#[ignore = "requires local WotLK maps and mmaps under WOW_TEST_DATA"]
fn frostmane_ground_route_plans_to_trigger_but_rejects_verified_cave_wall() {
    let dir =
        std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").expect("set WOW_TEST_DATA"));
    let terrain = TerrainSampler::new(dir.join("maps")).unwrap();
    let controller = MovementController::new_with_mmaps(terrain, dir.join("mmaps")).unwrap();
    let mut current = WorldPosition {
        map: 0,
        point: Vec3::new(-5_670.42, 687.54, 387.924),
        orientation: 0.,
    };
    let trigger = wow_domain::FROSTMANE_HOLD_TRIGGER;
    let destination = controller
        .project_grounded_waypoint(trigger)
        .expect("verified trigger must have an eligible nearby ground surface");
    assert!(destination.point.distance(trigger.point) <= 2.0);
    let route = controller
        .plan_route_cancellable(current, destination.point, &|| false)
        .expect("must have a ground route from the documented kill area to the trigger");
    assert!(route.points().last().unwrap().distance(destination.point) <= 3.);
    controller.install_route(route, current.point);
    for _ in 0..1_000 {
        if current.point.distance(destination.point) <= 3.0 {
            assert!(wow_domain::is_inside_frostmane_hold_trigger(current));
            panic!("the recorded cave-wall crossing must not be authorized");
        }
        match controller.next_step_with_3d_arrival(
            current,
            destination.point,
            3.0,
            LocomotionMode::Ground,
            true,
        ) {
            Ok(Some(step)) => {
                assert!(current.point.distance(step.next) <= 1.501);
                current.point = step.next;
            }
            Err(NavigationError::LocalGeometryBlocked) => {
                let evidence = controller.geometry_snapshot().unwrap();
                assert_eq!(evidence["static_clearance"], "blocked");
                assert_eq!(evidence["static_blocker"], "Md_Icecave02.wmo.vmo");
                assert!(
                    current
                        .point
                        .distance(Vec3::new(-5671.2207, 722.9741, 388.88766))
                        < 0.05,
                    "terminal position={current:?} evidence={evidence:?}"
                );
                return;
            }
            other => panic!(
                "invalid trigger route prefix at {current:?}: {other:?}; geometry {:?}",
                controller.geometry_snapshot()
            ),
        }
    }
    panic!("offline route did not reach verified Frostmane Hold exploration volume");
}
