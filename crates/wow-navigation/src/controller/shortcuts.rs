use super::*;

const MAX_ARC: f32 = 24.;
const MIN_SAVING: f32 = 0.10;
const MAX_PROBES: usize = 12;
const MAX_SAMPLES: usize = 96;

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
        for j in i + 1..points.len().min(i + 1 + MAX_SAMPLES) {
            arc += points[j - 1].distance(points[j]);
            if arc > MAX_ARC {
                break;
            }
            let chord = from.distance(points[j]);
            let saving = arc - chord;
            if chord >= 1. && saving >= MIN_SAVING && best.is_none_or(|(s, _)| saving > s) {
                best = Some((saving, j));
            }
        }
        if let Some((saving, j)) = best {
            bends.push((saving, i, j));
        }
    }
    bends.sort_by(|a, b| b.0.total_cmp(&a.0));
    bends.into_iter().map(|(_, i, j)| (i, j)).collect()
}

impl MovementController {
    /// Try shorter, connected ground legs on a validated ordinary route.
    /// The caller retains the original route until policy accepts the result.
    /// Only pass ordinary planner output, never recovery connectors or authored paths.
    pub fn shortcut_ground_route(
        &self,
        plan: &PlannedRoute,
        request: GroundStaticJoinRequest,
        cancelled: &(dyn Fn() -> bool + Sync),
        allowed: impl Fn(WorldPosition, Vec3) -> bool,
    ) -> Option<PlannedRoute> {
        if cancelled()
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
        let started = Instant::now();
        let mut edits = Vec::new();
        let mut probes = 0;
        for (i, j) in candidates(&plan.points, cancelled) {
            if cancelled() || probes == MAX_PROBES || started.elapsed() >= Duration::from_millis(90)
            {
                break;
            }
            if edits.iter().any(|(a, b, _)| i <= *b && *a <= j) || !ground(&plan.surfaces[i..=j]) {
                continue;
            }
            probes += 1;
            let from = WorldPosition {
                point: plan.points[i],
                ..request.current
            };
            let to = plan.points[j];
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
            {
                continue;
            }
            // A successful short preview does not prove the entire replacement.
            let steps = 64;
            let Some((_, end, true)) = self.prove_static_join_prefix(
                &leg,
                GroundStaticJoinRequest {
                    current: from,
                    destination: to,
                    acceptable_range: 0.05,
                    use_3d_arrival: false,
                    ..request
                },
                StaticJoinProofLimits {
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
    #[ignore = "requires WOW_TEST_DATA terrain, MMAP and VMAP"]
    fn checked_shortcuts_remove_zigzags_and_respect_risk() {
        let root = std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let controller = MovementController::new_with_mmaps_and_vmaps(
            TerrainSampler::new(root.join("maps")).unwrap(),
            root.join("mmaps"),
            root.join("vmaps"),
        )
        .unwrap()
        .with_maximum_step(0.7);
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
        let mut pose = current;
        let mut points = Vec::new();
        let mut surfaces = Vec::new();
        for (x, y) in [(4., 2.), (8., -2.), (12., 2.), (16., 0.)] {
            let point = Vec3::new(current.point.x + x, current.point.y + y, current.point.z);
            let leg = controller
                .plan_route_cancellable(pose, point, &|| false)
                .unwrap();
            pose.point = *leg.points.last().unwrap();
            let skip = usize::from(!points.is_empty());
            points.extend(leg.points.into_iter().skip(skip));
            surfaces.extend(leg.surfaces.into_iter().skip(skip));
        }
        let plan = planned_route(current.map, destination, points, surfaces).unwrap();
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
}
