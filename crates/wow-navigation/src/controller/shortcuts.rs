use super::*;

const MAX_ARC: f32 = 24.;
const MIN_SAVING: f32 = 0.10;
const MAX_PROBES: usize = 12;
const MAX_SAMPLES: usize = 96;
const LOOP_ARC: f32 = 120.;
const LOOP_SAMPLES: usize = 512;

// A return near an earlier point is a hint, never authority to skip a turn.
// A loop may close just short of its start or turn back along the same path.
fn near_return(from: Vec3, to: Vec3, arc: f32, chord: f32) -> bool {
    (0.0..=4.).contains(&chord) && arc >= 6. && arc >= 3. * chord && (from.z - to.z).abs() <= 0.6
}

// A lateral bypass can spend its entire preview walking away, then
// return to the same wall. Check through the return and the next approach.
pub(super) fn bypass_steps(points: &[Vec3], step: f32) -> usize {
    const NORMAL: usize = 48;
    const LIMIT: usize = 192;
    let Some(&start) = points.first() else {
        return NORMAL;
    };
    let mut arc = 0.;
    let mut steps = NORMAL;
    for pair in points.windows(2).take(LOOP_SAMPLES) {
        arc += pair[0].distance(pair[1]);
        if arc > LOOP_ARC {
            break;
        }
        if near_return(start, pair[1], arc, start.distance(pair[1])) {
            steps = (((arc + GROUND_PREVIEW_HORIZON_YARDS) / step).ceil() as usize)
                .clamp(NORMAL, LIMIT);
        }
    }
    steps
}

// Total horizontal change in heading, including turns at the two joins.
fn turning(points: &[Vec3]) -> f32 {
    let mut prior: Option<f32> = None;
    let mut total = 0.;
    for pair in points.windows(2) {
        let dx = pair[1].x - pair[0].x;
        let dy = pair[1].y - pair[0].y;
        if dx.hypot(dy) < 0.01 {
            continue;
        }
        let heading = dy.atan2(dx);
        if let Some(last) = prior {
            let (sin, cos) = (heading - last).sin_cos();
            total += sin.atan2(cos).abs();
        }
        prior = Some(heading);
    }
    total
}

fn length(points: &[Vec3]) -> f32 {
    points
        .windows(2)
        .map(|pair| pair[0].distance(pair[1]))
        .sum()
}

// The chord gives an upper bound on the saving. Only spend navigation
// queries on bends that can improve the route by a meaningful amount.
fn candidates(points: &[Vec3], cancelled: &dyn Fn() -> bool) -> Vec<(usize, usize)> {
    let mut bends = Vec::new();
    for (i, &from) in points.iter().enumerate() {
        if cancelled() {
            break;
        }
        let mut arc = 0.;
        let mut best = None;
        let mut loop_end = None;
        for j in i + 1..points.len().min(i + 1 + LOOP_SAMPLES) {
            arc += points[j - 1].distance(points[j]);
            if arc > LOOP_ARC {
                break;
            }
            let chord = from.distance(points[j]);
            let saving = arc - chord;

            if near_return(from, points[j], arc, chord) {
                // An exact return has priority over every nonzero chord. The
                // minimum traveled arc prevents duplicate samples from being loops.
                let score = if chord == 0. {
                    f32::INFINITY
                } else {
                    arc / chord
                };
                if loop_end.is_none_or(|(s, _)| score > s) {
                    loop_end = Some((score, j));
                }
            }
            if j - i <= MAX_SAMPLES
                && arc <= MAX_ARC
                && chord >= 1.
                && saving >= MIN_SAVING
                && best.is_none_or(|(s, _)| saving > s)
            {
                best = Some((saving, j));
            }
        }
        if let Some((saving, j)) = loop_end.or(best) {
            bends.push((loop_end.is_some(), saving, i, j));
        }
    }
    // Give near-returns priority over ordinary smoothing within the same budget.
    bends.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.total_cmp(&a.1)));
    bends.into_iter().map(|(_, _, i, j)| (i, j)).collect()
}

impl MovementController {
    /// Try shorter, connected ground legs on a validated ordinary route.
    /// The caller retains the original route until policy accepts the result.
    /// A complete recovery route can be shortened only beyond its checked prefix.
    pub fn shortcut_ground_route(
        &self,
        plan: &PlannedRoute,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<PlannedRoute> {
        if cancelled()
            || plan.replan_at_end
            || plan.map != request.current.map
            || plan.destination != request.destination
            || plan.points.last().is_none_or(|end| {
                end.distance(request.destination) > crate::vmap::FLOOR_MATCH_YARDS
            })
            || plan.integrity_issue().is_some()
            || !request.maximum_step.is_finite()
            || request.maximum_step <= 0.
        {
            return None;
        }
        let mut edits = Vec::new();
        let mut probes: Vec<(Vec3, Vec3)> = Vec::new();
        let offset = plan.connector_prefix_len;
        for (i, j) in candidates(plan.points.get(offset..)?, cancelled) {
            let (i, j) = (i + offset, j + offset);
            if cancelled() || probes.len() == MAX_PROBES {
                break;
            }
            if edits.iter().any(|(a, b, _)| i <= *b && *a <= j) || !ground(&plan.surfaces[i..=j]) {
                continue;
            }

            let from = WorldPosition {
                point: plan.points[i],
                ..request.current
            };
            let to = plan.points[j];
            // Do not spend every probe on adjacent samples of one blocked bend.
            if probes
                .iter()
                .any(|(a, b)| a.distance(from.point) < 2. && b.distance(to) < 2.)
            {
                continue;
            }
            probes.push((from.point, to));

            let Ok(leg) = self.plan_route_cancellable(from, to, cancelled) else {
                continue;
            };
            // Keep both seam points and their original floor identities.
            if leg.points.first() != Some(&from.point)
                || leg.points.last() != Some(&to)
                || !ground(&leg.surfaces)
                || leg.surfaces.first() != plan.surfaces.get(i)
                || leg.surfaces.last() != plan.surfaces.get(j)
                || length(&leg.points) + MIN_SAVING > length(&plan.points[i..=j])
                || leg.integrity_issue().is_some()
                || crate::route::GroundCost::measure(&leg.points, |p| p).prefers_detour(
                    crate::route::GroundCost::measure(&plan.points[i..=j], |p| p),
                )
            {
                continue;
            }
            // Do not replace a loop with another near-return.
            if near_return(from.point, to, length(&leg.points), from.point.distance(to)) {
                continue;
            }
            // A successful short preview does not prove the entire replacement.
            let steps = 64;
            let Some((_, end, true, _)) = self.prove_static_join_prefix(
                &leg,
                GroundStaticJoinRequest {
                    current: from,
                    destination: to,
                    acceptable_range: 0.05,
                    use_3d_arrival: false,
                    ..request
                },
                StaticJoinProofLimits {
                    allow_connector_end: false,
                    require_clear: false,
                    required: steps,
                    preferred: steps,
                    cancelled,
                    optional_cutoff: &|_| false,
                },
                &|_, step| step.is_none_or(|(pose, next)| allowed(pose, next)),
            ) else {
                continue;
            };
            if (end.point.z - to.z).abs() <= crate::vmap::FLOOR_MATCH_YARDS {
                edits.push((i, j, leg));
            }
        }
        if edits.is_empty() || cancelled() {
            return None;
        }
        let mut shorter = plan.clone();
        edits.sort_by_key(|(i, _, _)| std::cmp::Reverse(*i));
        for (i, j, leg) in edits {
            shorter.points.splice(i..=j, leg.points);
            shorter.surfaces.splice(i..=j, leg.surfaces);
        }
        (shorter.integrity_issue().is_none()
            && turning(&shorter.points) <= turning(&plan.points) + 0.001
            && !cancelled())
        .then_some(shorter)
    }
}

fn ground(surfaces: &[Option<RouteSurface>]) -> bool {
    surfaces
        .iter()
        .all(|s| s.is_some_and(|s| s.kind == crate::detour::SurfaceKind::Ground))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assets() -> MovementController {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7)
    }

    fn via(
        controller: &MovementController,
        current: WorldPosition,
        offsets: &[(f32, f32)],
    ) -> PlannedRoute {
        let mut pose = current;
        let mut points = Vec::new();
        let mut surfaces = Vec::new();
        for &(x, y) in offsets {
            let point = Vec3::new(current.point.x + x, current.point.y + y, current.point.z);
            let leg = controller
                .plan_route_cancellable(pose, point, &|| false)
                .unwrap();
            pose.point = *leg.points.last().unwrap();
            let skip = usize::from(!points.is_empty());
            points.extend(leg.points.into_iter().skip(skip));
            surfaces.extend(leg.surfaces.into_iter().skip(skip));
        }
        planned_route(current.map, pose.point, points, surfaces).unwrap()
    }

    #[test]
    fn repeated_small_turns_add_up_but_straight_paths_need_no_probes() {
        let mut path: Vec<_> = (0..17).map(|i| Vec3::new(i as f32, 0., 0.)).collect();
        assert!(candidates(&path, &|| false).is_empty());
        for p in path.iter_mut().skip(1).step_by(2) {
            p.y = 0.18;
        }
        assert_eq!(candidates(&path, &|| false)[0], (0, 16));
        assert!(candidates(&path, &|| true).is_empty());
        assert!(turning(&path) > 4.);
    }

    #[test]
    fn exact_and_subthreshold_returns_extend_checked_bypass() {
        let start = Vec3::new(0., 0., 0.);
        for offset in [0., 0.01, 0.149, 0.15, 0.2] {
            let end = Vec3::new(offset, 0., 0.);
            let path = [start, Vec3::new(8., 0., 0.), Vec3::new(8., 4., 0.), end];
            assert!(near_return(start, end, length(&path), start.distance(end)));
            assert_eq!(candidates(&path, &|| false)[0], (0, 3));
            assert!(bypass_steps(&path, 0.2) > 48);
        }
        let duplicate = [start, start, Vec3::new(1., 0., 0.)];
        assert!(!near_return(start, start, 0., 0.));
        assert!(candidates(&duplicate, &|| false).is_empty());
        assert_eq!(bypass_steps(&duplicate, 0.2), 48);
        assert!(!near_return(start, Vec3::new(0., 0., 1.), 15., 1.));
    }

    #[test]
    fn circles_beyond_the_smoothing_window_and_near_closures() {
        let circle: Vec<_> = (0..=180)
            .map(|i| {
                let (sin, cos) = (i as f32 * 6.24 / 180.).sin_cos();
                Vec3::new(8. * cos, 8. * sin, 0.)
            })
            .collect();
        assert_eq!(candidates(&circle, &|| false)[0], (0, 180));
        assert!(!near_return(
            circle[0],
            Vec3 {
                z: 3.,
                ..circle[180]
            },
            50.,
            3.
        ));
        assert!(!near_return(circle[0], circle[180], 0.4, 0.34));
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA terrain, MMAP and VMAP"]
    fn bypass_must_check_the_return_to_the_blocked_start() {
        let nav = assets();
        let current = WorldPosition {
            map: 0,
            point: Vec3::new(-6461.026, 527.2609, 385.87164),
            orientation: -1.456762,
        };
        let destination = Vec3::new(-6458.3535, 522.84186, 385.9947);
        let via = Vec3::new(-6445.623, 536.57544, 385.87164);
        let plan = nav
            .plan_ground_route_via(current, via, destination, &|| false)
            .unwrap();
        let request = GroundStaticJoinRequest {
            current,
            destination,
            maximum_step: 0.7,
            acceptable_range: 0.75,
            use_3d_arrival: false,
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
        };
        assert!(!nav.checked_bypass_prefix(&plan, request, &|| false, |_, _| true));
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA terrain, MMAP and VMAP"]
    fn checked_shortcuts_remove_zigzags_and_respect_risk() {
        let controller = assets();
        let current = WorldPosition {
            map: 0,
            point: Vec3::new(-6240., 331., 383.),
            orientation: 0.,
        };
        let destination = Vec3::new(-6224., 331., 383.);
        let request = GroundStaticJoinRequest {
            current,
            destination,
            maximum_step: 0.7,
            acceptable_range: 3.75,
            use_3d_arrival: true,
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
        };
        let mut plan = via(
            &controller,
            current,
            &[(4., 2.), (8., -2.), (12., 2.), (16., 0.)],
        );
        plan.destination = destination;
        assert!(controller.checked_bypass_prefix(&plan, request, &|| false, |_, _| true));
        let run = |allow| controller.shortcut_ground_route(&plan, request, &|| false, |_, _| allow);
        assert!(run(false).is_none());
        let shorter = run(true).expect("clear shortcut");
        eprintln!(
            "length {} -> {}, turn {} -> {}",
            length(&plan.points),
            length(&shorter.points),
            turning(&plan.points).to_degrees(),
            turning(&shorter.points).to_degrees()
        );
        assert!(length(&shorter.points) < length(&plan.points));
        assert!(turning(&shorter.points) < turning(&plan.points));
        assert_eq!(shorter.points.first(), plan.points.first());
        assert_eq!(shorter.points.last(), plan.points.last());
        assert_eq!(shorter.destination, destination);
        assert!(controller.checked_bypass_prefix(&shorter, request, &|| false, |_, _| true));
        let mut unknown = plan.clone();
        unknown.surfaces.fill(None);
        assert!(
            controller
                .shortcut_ground_route(&unknown, request, &|| false, |_, _| true)
                .is_none()
        );
        assert!(controller.installed_route_revision().is_none());
        assert!(
            controller
                .shortcut_ground_route(&plan, request, &|| true, |_, _| true)
                .is_none()
        );
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA terrain, MMAP and VMAP"]
    fn long_loop_requires_a_checked_connection() {
        let nav = assets();
        let current = WorldPosition {
            map: 0,
            point: Vec3::new(-6240., 331., 383.),
            orientation: 0.,
        };
        let mut plan = via(
            &nav,
            current,
            &[(12., 0.), (12., 5.), (0., 5.), (0., 1.), (-6., 1.)],
        );
        plan.connector_prefix_len = 2;
        let request = GroundStaticJoinRequest {
            current,
            destination: plan.destination,
            maximum_step: 0.7,
            acceptable_range: 1.,
            use_3d_arrival: true,
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
        };
        assert!(plan.integrity_issue().is_none());
        let shorter = nav
            .shortcut_ground_route(&plan, request, &|| false, |_, _| true)
            .expect("checked loop removal");
        eprintln!(
            "LOOP {} -> {}",
            length(&plan.points),
            length(&shorter.points)
        );
        assert_eq!(shorter.points[..2], plan.points[..2]);
        assert_eq!(shorter.surfaces[..2], plan.surfaces[..2]);
        assert!(length(&plan.points) - length(&shorter.points) > MAX_ARC);
        assert!(nav.checked_bypass_prefix(&shorter, request, &|| false, |_, _| true));
        assert!(
            nav.shortcut_ground_route(&plan, request, &|| false, |_, _| false)
                .is_none()
        );
        plan.replan_at_end = true;
        assert!(
            nav.shortcut_ground_route(&plan, request, &|| false, |_, _| true)
                .is_none()
        );
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA terrain, MMAP and VMAP"]
    fn recorded_ice_cave_preserves_recovery_steps() {
        let nav = assets();
        let current = WorldPosition {
            map: 0,
            point: Vec3::new(-6487.7983, 485.7371, 387.69763),
            orientation: -2.90039,
        };
        let destination = Vec3::new(-6508.82, 300.758, 370.446);
        let request = GroundStaticJoinRequest {
            current,
            destination,
            maximum_step: 0.7,
            acceptable_range: 18.,
            use_3d_arrival: true,
            context: GroundPreviewContext {
                stamp: ValidityStamp::default(),
                character: 1,
            },
        };
        let mut plan = nav
            .plan_route_cancellable(current, destination, &|| false)
            .unwrap();
        plan.connector_prefix_len = 12;
        let run = |p: &PlannedRoute| nav.shortcut_ground_route(p, request, &|| false, |_, _| true);
        // Different map routes can have no safe shortcut after the entrance.
        if let Some(shorter) = run(&plan) {
            assert_eq!(shorter.points[..12], plan.points[..12]);
            assert_eq!(shorter.surfaces[..12], plan.surfaces[..12]);
            assert!(length(&shorter.points) < length(&plan.points));
            assert!(turning(&shorter.points) <= turning(&plan.points) + 0.001);
        }
        plan.connector_prefix_len = plan.points.len();
        assert!(run(&plan).is_none());
    }
}
