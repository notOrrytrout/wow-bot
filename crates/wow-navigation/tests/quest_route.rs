use wow_domain::{Vec3, WorldPosition};
use wow_navigation::*;
// Offline regression for the long outdoor and tunnel route to quest 287.
#[test]
#[ignore = "requires local WotLK maps and mmaps under WOW_TEST_DATA"]
fn quest_route_crosses_tile_seams_and_reaches_search_radius() {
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
    c.install_route(plan, p.point);
    let mut cur = p;
    for i in 0..6000 {
        let limit = if i % 100 < 50 { 0.455 } else { 0.7 };
        if cur.point.distance(dest) < 18.0 {
            eprintln!(
                "arrived after {i} steps, distance {}",
                cur.point.distance(dest)
            );
            return;
        }
        let step = c
            .clone()
            .with_maximum_step(limit)
            .next_step_with_3d_arrival(cur, dest, 18.0, LocomotionMode::Ground, true)
            .expect("valid ground step")
            .expect("route ended outside search radius");
        assert!(step.next.is_finite());
        assert!(step.next.distance(cur.point) <= limit + 0.001);
        cur.point = step.next;
    }
    panic!("did not reach the objective area from {p:?}, last position {cur:?}");
}
