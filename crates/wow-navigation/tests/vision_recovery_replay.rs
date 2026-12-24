//! Offline replay of the captured steep detail and two inn stair approaches.
use wow_domain::{Vec3, WorldPosition};
use wow_navigation::{LocomotionMode, MovementController, TerrainSampler};

#[test]
#[ignore = "requires local extracted maps, mmaps and vmaps under WOW_TEST_DATA"]
fn captured_steep_route_and_stair_contacts_use_checked_steps() {
    let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
    for (start, goal, count, shortened_first) in [
        (
            Vec3::new(-9112.135, -42.51919, 86.28967),
            Vec3::new(-9_056.48, -460.903, 72.8318),
            10,
            false,
        ),
        (
            Vec3::new(-9458.137, 45.822636, 56.606308),
            Vec3::new(-9462.66, 16.1915, 57.0459),
            10,
            true,
        ),
        (
            Vec3::new(-9478.273, 22.21049, 56.66531),
            Vec3::new(-9460.3, 31.9389, 57.0494),
            5,
            false,
        ),
    ] {
        let c = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
        let mut pose = WorldPosition {
            map: 0,
            point: start,
            orientation: 0.,
        };
        let plan = c
            .plan_route_cancellable_with_straightness(pose, goal, 0.7, &|| false)
            .unwrap();
        assert!(
            plan.integrity_issue().is_none(),
            "start={start:?} integrity={:?}",
            plan.integrity_issue()
        );
        c.install_route(plan, start);
        for index in 0..count {
            let step = c
                .next_step_with_3d_arrival(pose, goal, 0., LocomotionMode::Ground, true)
                .unwrap()
                .unwrap();
            let distance = pose.point.distance(step.next);
            assert!(distance > 0.1 && distance <= 0.701);
            if index == 0 {
                assert_eq!(
                    c.geometry_snapshot().unwrap()["shortened_for_static_obstruction"],
                    shortened_first
                );
            }
            pose.point = step.next;
        }
    }
}
