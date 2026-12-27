use std::path::PathBuf;
use wow_domain::{Vec3, WorldPosition};
use wow_navigation::{
    GroundPreviewContext, GroundStaticJoinRequest, MovementController, TerrainSampler,
};

fn assets() -> Option<MovementController> {
    let root = PathBuf::from(
        std::env::var_os("WOW_TEST_DATA")
            .unwrap_or_else(|| "/Volumes/SSD/WoWDev/azeroth-server/data".into()),
    );
    if !root.join("maps").exists() || !root.join("mmaps").exists() || !root.join("vmaps").exists() {
        return None;
    }
    Some(
        MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7),
    )
}

#[test]
fn durnan_furcutter_corner_bypass_succeeds_from_blocked_wall() {
    let Some(nav) = assets() else {
        return;
    };
    let durnan = Vec3::new(-6058.379, 385.14322, 393.05124);
    let stop = WorldPosition {
        map: 0,
        point: Vec3::new(-6065.64, 385.51, 393.60),
        orientation: 0.0,
    };
    let req = GroundStaticJoinRequest {
        current: stop,
        destination: durnan,
        maximum_step: 0.7,
        acceptable_range: 0.6,
        use_3d_arrival: true,
        context: GroundPreviewContext {
            stamp: Default::default(),
            character: 1,
        },
    };
    let base = nav.plan_route_cancellable(stop, durnan, &|| false).unwrap();
    let (_, blocked) = nav.preview_ground_bypass_candidate(&base, req, false, &|| false);
    let blocked = blocked.expect("direct route should witness the Anvilmar wall");
    let bypass = nav
        .plan_local_bypass(
            &blocked,
            std::time::Instant::now() + std::time::Duration::from_secs(5),
            &|| false,
            |_, _| true,
            |_| true,
        )
        .expect("bypass planning should not error")
        .expect("corner bypass should find a checked path around the wall to Durnan Furcutter");
    assert_eq!(bypass.plan.integrity_issue(), None);
    assert_eq!(bypass.plan.points().last().copied(), Some(durnan));
}

#[test]
fn coldridge_long_route_collapses_exact_point_loops() {
    let Some(nav) = assets() else {
        return;
    };
    let start = WorldPosition {
        map: 0,
        point: Vec3::new(-6314.91, 448.05, 382.78),
        orientation: 0.0,
    };
    let dest = Vec3::new(-6374.81, 773.704, 386.213);
    let plan = nav.plan_route_cancellable(start, dest, &|| false).unwrap();
    assert_eq!(plan.integrity_issue(), None);
}
