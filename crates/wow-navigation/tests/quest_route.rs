use wow_domain::{Vec3, WorldPosition};
use wow_navigation::*;
// Offline regression for the long outdoor and tunnel route to quest 287.
#[test]
#[ignore = "requires local WotLK maps and mmaps under WOW_TEST_DATA"]
fn quest_route_plans_to_search_radius_but_rejects_verified_crate() {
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
    let plan = c.plan_route_cancellable(p, dest, &|| false).unwrap();
    assert!(plan.points().last().unwrap().distance(dest) < 18.);
    c.install_route(plan, p.point);
    let mut cur = p;
    let mut previous = 0f32;
    let mut short_steps = 0;
    let mut reversals = 0;
    for i in 0..6000 {
        let limit = if i % 100 < 50 { 0.455 } else { 0.7 };
        if cur.point.distance(dest) < 18.0 {
            eprintln!(
                "{short_steps} short steps, {reversals} sharp reversals, arrived after {i} steps, distance {}",
                cur.point.distance(dest)
            );
            assert!(short_steps * 100 < i, "frequent short steps on quest 287");
            assert!(reversals < 10, "repeated vertical corrections on quest 287");
            panic!("the recorded crate crossing must not be authorized");
        }
        let result = c
            .clone()
            .with_maximum_step(limit)
            .next_step_with_3d_arrival(cur, dest, 18.0, LocomotionMode::Ground, true);
        let step = match result {
            Ok(Some(step)) => step,
            Err(NavigationError::LocalGeometryBlocked) => {
                let evidence = c.geometry_snapshot().unwrap();
                assert_eq!(evidence["static_clearance"], "blocked");
                assert_eq!(evidence["static_blocker"], "Crate02.m2.vmo");
                assert!(
                    cur.point
                        .distance(Vec3::new(-6219.5044, 321.47955, 383.23325))
                        < 0.05
                );
                // The old long route was static-support-only. It remains
                // plannable, but the actual crate cannot be crossed.
                assert!(i > 20);
                return;
            }
            other => panic!(
                "invalid route prefix at {cur:?}: {other:?}; geometry {:?}",
                c.geometry_snapshot()
            ),
        };
        assert!(step.next.is_finite());
        assert!(step.next.distance(cur.point) <= limit + 0.001);
        if step.next.distance(cur.point) < 0.8 * limit {
            short_steps += 1;
        }
        let dz = step.next.z - cur.point.z;
        if previous * dz < 0. && previous.abs().min(dz.abs()) > 0.1 {
            reversals += 1;
        }
        previous = dz;
        cur.point = step.next;
    }
    panic!("did not reach the objective area from {p:?}, last position {cur:?}");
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
                        .distance(Vec3::new(-5671.266, 722.6027, 388.87793))
                        < 0.05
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
