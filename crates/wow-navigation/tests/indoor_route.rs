use wow_domain::{Vec3, WorldPosition};
use wow_navigation::{LocomotionMode, MovementController, TerrainSampler};

#[test]
#[ignore = "requires WOW_TEST_DATA with local maps and mmaps"]
fn sampled_portal_route_smooths_recorded_zigzags_without_changing_arrival() {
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
        let Some(step) = controller
            .next_step(current, destination, 0.5, LocomotionMode::Ground)
            .expect("normal movement collision, surface and step checks still pass")
        else {
            assert!(current.point.distance(destination) <= 0.5);
            return;
        };
        assert!(current.point.distance(step.next) <= 0.701);
        current.point = step.next;
    }
    panic!("smoothed route did not reach its original destination");
}

#[test]
#[ignore = "requires WOW_TEST_DATA with local maps and mmaps"]
fn jarven_approach_removes_upper_floor_hairpins_without_cutting_the_stairs() {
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
    let mut saw_stairs = false;
    let heading = |a: Vec3, b: Vec3| (b.y - a.y).atan2(b.x - a.x).to_degrees();
    for step_number in 0..160 {
        let Some(step) = controller
            .next_step_with_3d_arrival(player, destination, 2.0, LocomotionMode::Ground, true)
            .expect("normal movement geometry and floor checks still pass")
        else {
            assert!(player.point.distance(destination) <= 2.0);
            assert!(saw_stairs);
            // Original replay took 80 steps and reversed twice at 155°/168°.
            assert!(step_number < 75);
            assert!(
                peak_upper_turn < 100.,
                "upper floor turned {peak_upper_turn}°"
            );
            return;
        };
        assert!(player.point.distance(step.next) <= 0.701);
        if player.point.y > -538.0
            && player.point.z > 398.5
            && let Some(prev) = previous
        {
            let turn = (heading(player.point, step.next) - heading(prev, player.point) + 180.0)
                .rem_euclid(360.)
                - 180.0;
            peak_upper_turn = peak_upper_turn.max(turn.abs());
        }
        if step.next.y < -548.5 && step.next.z > 398.5 {
            saw_stairs = true;
        }
        previous = Some(player.point);
        player.point = step.next;
    }
    panic!("replay did not reach the lower floor");
}
