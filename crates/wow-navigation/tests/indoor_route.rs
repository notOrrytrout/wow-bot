use wow_domain::{Vec3, WorldPosition};
use wow_navigation::{LocomotionMode, MovementController, NavigationError, TerrainSampler};

#[test]
#[ignore = "requires WOW_TEST_DATA with local maps and mmaps"]
fn sampled_portal_route_preserves_shape_but_rejects_verified_fence() {
    let data = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = MovementController::new_with_mmaps(
        TerrainSampler::new(data.join("maps")).unwrap(),
        data.join("mmaps"),
    )
    .unwrap();
    let start = WorldPosition {
        map: 0,
        point: Vec3::new(-5575.491, -466.65744, 401.26355),
        orientation: 0.,
    };
    let destination = Vec3::new(-5607.24, -547.934, 392.985);
    let route = controller
        .plan_route_cancellable(start, destination, &|| false)
        .unwrap();
    let points = route.points();
    let high_turn_near = |at: Vec3| {
        points
            .windows(3)
            .filter(|w| w[1].distance(at) < 2.5)
            .map(|w| {
                let (ux, uy) = (w[1].x - w[0].x, w[1].y - w[0].y);
                let (vx, vy) = (w[2].x - w[1].x, w[2].y - w[1].y);
                (ux * vy - uy * vx)
                    .atan2(ux * vx + uy * vy)
                    .abs()
                    .to_degrees()
            })
            .reduce(f32::max)
            .expect("smoothed route still traverses the original neighborhood")
    };
    // The unchanged fallback was 57.5° and 113.4° in these two neighborhoods.
    assert!(high_turn_near(Vec3::new(-5591.331, -493.32422, 398.2657)) < 30.);
    assert!(high_turn_near(Vec3::new(-5583.972, -525.5015, 400.76242)) < 45.);
    // Preserve the original projected destination, not a nearby lower floor.
    assert!(
        points
            .last()
            .unwrap()
            .distance(Vec3::new(-5607.24, -547.934, 393.94882))
            < 0.01
    );

    controller.install_route(route, start.point);
    let controller = controller.with_maximum_step(0.7);
    let mut current = start;
    for _ in 0..500 {
        match controller.next_step(current, destination, 0.5, LocomotionMode::Ground) {
            Ok(Some(step)) => {
                assert!(current.point.distance(step.next) <= 0.701);
                current.point = step.next;
            }
            Err(NavigationError::LocalGeometryBlocked) => {
                // The original support-only replay crossed a verified M2
                // fence body margin. Keep route-shape assertions above, but
                // never require execution to reach the target through it.
                let evidence = controller.geometry_snapshot().unwrap();
                assert_eq!(evidence["static_clearance"], "blocked");
                assert_eq!(evidence["static_blocker"], "Dunmoroghstonefence01.m2.vmo");
                assert!(
                    current
                        .point
                        .distance(Vec3::new(-5586.0273, -476.6946, 397.61664))
                        < 0.05,
                    "terminal position={current:?} evidence={evidence:?}"
                );
                return;
            }
            other => panic!(
                "expected supported prefix then static fence rejection: {other:?}; geometry {:?}",
                controller.geometry_snapshot()
            ),
        }
    }
    panic!("the known fence crossing must not be authorized");
}

#[test]
#[ignore = "requires WOW_TEST_DATA with local maps and mmaps"]
fn jarven_route_preserves_stairs_and_rejects_verified_railing() {
    let data = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    let controller = MovementController::new_with_mmaps(
        TerrainSampler::new(data.join("maps")).unwrap(),
        data.join("mmaps"),
    )
    .unwrap();
    let start = WorldPosition {
        map: 0,
        point: Vec3::new(-5601.204, -530.81464, 399.65298),
        orientation: 3.047088,
    };
    let destination = Vec3::new(-5605.96, -544.451, 392.53);
    let route = controller
        .plan_route_cancellable(start, destination, &|| false)
        .unwrap();
    let lower_projected_endpoint = Vec3::new(-5605.96, -544.451, 392.63208);
    assert!(
        route
            .points()
            .last()
            .unwrap()
            .distance(lower_projected_endpoint)
            < 0.01
    );
    // The route must still go around to the known stair entrance, not jump
    // vertically through the upstairs walkable surface over the destination.
    assert!(
        route
            .points()
            .iter()
            .any(|point| point.y < -548.5 && point.z > 398.5)
    );

    controller.install_route(route, start.point);
    let controller = controller.with_maximum_step(0.7);
    let mut player = start;
    let mut previous = None;
    let mut peak_upper_turn = 0.0_f32;
    let mut crossed_low_stair = false;
    let heading = |a: Vec3, b: Vec3| (b.y - a.y).atan2(b.x - a.x).to_degrees();
    for step_number in 0..160 {
        let step = match controller.next_step_with_3d_arrival(
            player,
            destination,
            2.0,
            LocomotionMode::Ground,
            true,
        ) {
            Ok(Some(step)) => step,
            Err(NavigationError::LocalGeometryBlocked) => {
                let evidence = controller.geometry_snapshot().unwrap();
                assert_eq!(evidence["static_clearance"], "blocked");
                assert_eq!(evidence["static_blocker"], "Snow_Inn.wmo.vmo");
                assert!(
                    player
                        .point
                        .distance(Vec3::new(-5605.463, -546.58, 399.099))
                        < 0.05
                );
                // The preceding real stair tread must still be traversable.
                assert!(crossed_low_stair);
                assert!(step_number < 75);
                assert!(
                    peak_upper_turn < 100.,
                    "upper floor turned {peak_upper_turn}°"
                );
                return;
            }
            other => panic!(
                "expected valid stair prefix then static railing rejection: {other:?}; geometry {:?}",
                controller.geometry_snapshot()
            ),
        };
        assert!(player.point.distance(step.next) <= 0.701);
        if player.point.y > -538.0
            && player.point.z > 398.5
            && let Some(prev) = previous
        {
            let turn = (heading(player.point, step.next) - heading(prev, player.point) + 180.)
                .rem_euclid(360.)
                - 180.;
            peak_upper_turn = peak_upper_turn.max(turn.abs());
        }
        if step.next.distance(Vec3::new(-5597.389, -533.944, 399.096)) < 0.1 {
            crossed_low_stair = true;
        }
        previous = Some(player.point);
        player.point = step.next;
    }
    panic!("the known railing crossing must not be authorized");
}
