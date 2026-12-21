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
