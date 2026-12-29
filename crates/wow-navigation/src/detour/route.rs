//! Navigation route responsibilities.

#[allow(unused_imports)]
use super::cache::*;
use super::corridor::RouteBuildTrace;
#[allow(unused_imports)]
use super::format::*;
#[allow(unused_imports)]
use super::graph::*;
#[allow(unused_imports)]
use super::*;

pub(super) fn ensure_route_not_cancelled(cancelled: &(dyn Fn() -> bool + Sync)) -> Result<()> {
    if cancelled() {
        return Err(NavigationError::Cancelled.into());
    }
    Ok(())
}

impl DetourPoint {
    pub(super) fn world_point(self) -> wow_domain::Vec3 {
        let (x, y, z) = self.to_wow();
        wow_domain::Vec3::new(x, y, z)
    }

    pub(super) fn to_wow_array(self) -> [f32; 3] {
        let (x, y, z) = self.to_wow();
        [x, y, z]
    }
}

pub(super) fn wow_grid(x: f32, y: f32) -> Result<(i32, i32)> {
    if !x.is_finite() || !y.is_finite() {
        bail!("navigation position is not finite");
    }
    let index = |world| {
        crate::terrain::grid_coordinate(world)
            .map(|grid| grid as i32)
            .map_err(|_| anyhow::anyhow!("navigation position is outside the extracted map grid"))
    };
    Ok((index(x)?, index(y)?))
}

pub(super) fn route_endpoint(end: (f32, f32, f32)) -> Result<DetourPoint> {
    DetourPoint::from_wow(end.0, end.1, end.2)
}

pub(super) fn validate_tile_coordinates(params: &NavMeshParams, tile: &DetourTile) -> Result<()> {
    let expected_x = ((tile.header.bounds_min[0] - params.origin[0]) / params.tile_width).round();
    let expected_y = ((tile.header.bounds_min[2] - params.origin[2]) / params.tile_height).round();
    if expected_x != tile.header.x as f32 || expected_y != tile.header.y as f32 {
        bail!("movement-map tile coordinates do not match the map parameters");
    }
    Ok(())
}

pub(super) fn route_loaded_tiles(
    tiles: &[DetourTile],
    start: DetourPoint,
    end: DetourPoint,
    allow_water: bool,
    max_visited: usize,
) -> Result<Vec<DetourPoint>> {
    let never_cancelled = || false;
    route_loaded_tiles_with_tuning(
        tiles,
        start,
        end,
        allow_water,
        max_visited,
        &NavigationTuning::default(),
        &never_cancelled,
    )
}

pub(super) fn route_loaded_tiles_with_tuning(
    tiles: &[DetourTile],
    start: DetourPoint,
    end: DetourPoint,
    allow_water: bool,
    max_visited: usize,
    tuning: &NavigationTuning,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<DetourPoint>> {
    route_loaded_tiles_with_graph(
        tiles,
        start,
        end,
        allow_water,
        max_visited,
        tuning,
        cancelled,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn route_loaded_tiles_with_graph(
    tiles: &[DetourTile],
    start: DetourPoint,
    end: DetourPoint,
    allow_water: bool,
    max_visited: usize,
    tuning: &NavigationTuning,
    cancelled: &(dyn Fn() -> bool + Sync),
    cached_graph: Option<&RouteGraph>,
) -> Result<Vec<DetourPoint>> {
    route_loaded_tiles_with_graph_observed(
        tiles,
        start,
        end,
        allow_water,
        max_visited,
        tuning,
        cancelled,
        cached_graph,
        false,
        &mut None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn route_loaded_tiles_with_graph_observed(
    tiles: &[DetourTile],
    start: DetourPoint,
    end: DetourPoint,
    allow_water: bool,
    max_visited: usize,
    tuning: &NavigationTuning,
    cancelled: &(dyn Fn() -> bool + Sync),
    cached_graph: Option<&RouteGraph>,
    capture: bool,
    trace: &mut Option<RouteBuildTrace>,
) -> Result<Vec<DetourPoint>> {
    ensure_route_not_cancelled(cancelled)?;
    let requested_start = start;
    let requested_end = end;
    let start = match nearest_loaded_polygon(tiles, start, allow_water, tuning) {
        Some(start) => start,
        None => {
            let diagnostic =
                log_nearest_polygon_failure("start", tiles, start, allow_water, tuning);
            return Err(NavigationError::NoNearbyPolygon {
                endpoint: NavigationEndpoint::Start,
                detail: Some(diagnostic),
            }
            .into());
        }
    };
    let end = match nearest_loaded_polygon(tiles, end, allow_water, tuning) {
        Some(end) => end,
        None => {
            // Relative/exploration destinations are semantic requests, not authoritative
            // coordinates. A raw endpoint can land a few yards beside the walkable mesh
            // (cliff edge, building footprint, terrain seam). Keep the start strict, but
            // allow the destination to project to a nearby walkable polygon before failing.
            let projected = nearest_loaded_polygon_with_extents(
                tiles,
                end,
                tuning.destination_projection_horizontal_yards,
                // Keep destination projection on the same walkable surface.
                // Widening this value can snap a destination to another floor
                // or navigation plane and make the next movement packet look
                // like a teleport to AzerothCore. Normal terrain reconciliation
                // is the upper bound; off-mesh server transitions use their
                // explicit transition path instead.
                tuning
                    .nearest_vertical_yards
                    .min(tuning.max_terrain_height_reconcile_yards.max(1.0)),
                allow_water,
            );
            match projected {
                Some(projected) => {
                    let requested = end.to_wow();
                    let snapped = projected.1.to_wow();
                    tracing::info!(
                        requested_x = requested.0,
                        requested_y = requested.1,
                        snapped_x = snapped.0,
                        snapped_y = snapped.1,
                        snap_distance = (requested.0 - snapped.0).hypot(requested.1 - snapped.1),
                        vertical_snap = (requested.2 - snapped.2).abs(),
                        "projected movement destination onto nearby walkable navigation mesh"
                    );
                    projected
                }
                None => {
                    let diagnostic =
                        log_nearest_polygon_failure("destination", tiles, end, allow_water, tuning);
                    return Err(NavigationError::NoNearbyPolygon {
                        endpoint: NavigationEndpoint::Destination,
                        detail: Some(diagnostic),
                    }
                    .into());
                }
            }
        }
    };
    let built_graph;
    let graph = match cached_graph {
        Some(graph) => graph,
        None => {
            built_graph = build_graph(tiles, allow_water, cancelled)?;
            &built_graph
        }
    };
    match route_between_loaded_polygons(
        tiles,
        graph,
        start,
        end,
        max_visited,
        tuning,
        cancelled,
        capture,
        trace,
    ) {
        Ok(route) => Ok(route),
        Err(primary_error) => {
            // Alternate endpoint polygons are a recovery for endpoints that had
            // to be projected onto the mesh. If both requested endpoints were
            // already represented exactly, changing either polygon would route
            // to a different physical endpoint and can bridge genuinely
            // disconnected components.
            let endpoint_projection_recovery_allowed = distance3(requested_start, start.1)
                > PORTAL_EPSILON
                || distance3(requested_end, end.1) > PORTAL_EPSILON;
            if endpoint_projection_recovery_allowed
                && matches!(
                    primary_error.downcast_ref::<NavigationError>(),
                    Some(NavigationError::Disconnected { .. })
                )
            {
                let starts = nearest_loaded_polygons(
                    tiles,
                    start.1,
                    tuning.nearest_horizontal_yards,
                    tuning.nearest_vertical_yards,
                    allow_water,
                    8,
                );
                let ends = nearest_loaded_polygons(
                    tiles,
                    end.1,
                    tuning.nearest_horizontal_yards,
                    tuning.nearest_vertical_yards,
                    allow_water,
                    8,
                );
                for candidate_start in &starts {
                    for candidate_end in &ends {
                        if candidate_start.0 == start.0 && candidate_end.0 == end.0 {
                            continue;
                        }
                        if let Ok(route) = route_between_loaded_polygons(
                            tiles,
                            graph,
                            *candidate_start,
                            *candidate_end,
                            max_visited,
                            tuning,
                            cancelled,
                            capture,
                            trace,
                        ) {
                            tracing::info!(
                                "recovered navigation route using alternate endpoint polygons"
                            );
                            return Ok(route);
                        }
                    }
                }
            }
            if let Some(route) = route_to_off_mesh_transition_entry(
                tiles,
                graph,
                (start, end),
                allow_water,
                max_visited,
                tuning,
                cancelled,
            )? {
                return Ok(route);
            }
            Err(primary_error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn route_between_loaded_polygons(
    tiles: &[DetourTile],
    graph: &RouteGraph,
    start: (PolygonRef, DetourPoint),
    end: (PolygonRef, DetourPoint),
    max_visited: usize,
    tuning: &NavigationTuning,
    cancelled: &(dyn Fn() -> bool + Sync),
    capture: bool,
    trace: &mut Option<RouteBuildTrace>,
) -> Result<Vec<DetourPoint>> {
    if !graph.same_component(start.0, end.0) {
        return Err(NavigationError::Disconnected { explored: None }.into());
    }
    let mut direct_trace = capture.then(|| RouteBuildTrace::direct(start.0));
    if let Some(route) = connected_direct_surface_route_observed(
        tiles,
        graph.edges(),
        start,
        end,
        tuning.terrain_sample_spacing_yards,
        cancelled,
        direct_trace.as_mut(),
    )? {
        let measure = |path: &[DetourPoint]| {
            crate::route::GroundCost::measure(path, DetourPoint::world_point)
        };
        let direct = measure(&route);
        // Keep the fast path on easy ground. For steep legs, try one
        // bounded search without expanded budgets or exclusion retries.
        if start.0 != end.0 && direct.worth_comparing() {
            let alternate = crate::timing::measure(
                |t| &mut t.polygon_search_us,
                || {
                    search_corridor(
                        tiles,
                        graph.edges(),
                        start.0,
                        end.0,
                        max_visited,
                        CorridorSearch::Gentle,
                        cancelled,
                    )
                },
            )
            .and_then(|corridor| {
                corridor_surface_route(
                    tiles,
                    graph.edges(),
                    &corridor,
                    start.1,
                    end.1,
                    tuning.terrain_sample_spacing_yards,
                    cancelled,
                )
                .map(|route| (route, corridor))
            });
            ensure_route_not_cancelled(cancelled)?;
            if let Ok((alternate, corridor)) = alternate {
                let cost = measure(&alternate);
                if direct.prefers_detour(cost) {
                    tracing::info!(?direct, alternate = ?cost, execution_points = alternate.len(),
                        "selected a gentler connected ground route");
                    if capture {
                        *trace = Some(RouteBuildTrace::graph(corridor, graph.edges()));
                    }
                    return Ok(alternate);
                }
            }
        }
        let direct = (end.1.x - start.1.x).hypot(end.1.z - start.1.z);
        let length = route
            .windows(2)
            .map(|pair| (pair[1].x - pair[0].x).hypot(pair[1].z - pair[0].z))
            .sum::<f32>();
        tracing::info!(
            direct_yards = direct,
            route_yards = length,
            route_yards_basis = "planar_yards",
            direct_yards_basis = "planar_yards",
            execution_points = route.len(),
            "using connected near-direct mmap surface route"
        );
        *trace = direct_trace;
        return Ok(route);
    }
    let mut excluded = HashSet::new();
    let mut grade_failure = None::<String>;
    // Try the normal corridor plus at most three specific edge exclusions.
    // All smoothing and fallback routes receive the same exact grade gate.
    for attempt in 0..=3 {
        let corridor = match crate::timing::measure(
            |t| &mut t.polygon_search_us,
            || {
                find_loaded_path_with_retry(
                    tiles,
                    graph,
                    start.0,
                    end.0,
                    max_visited,
                    tuning.long_route_max_visited_nodes,
                    &excluded,
                    cancelled,
                )
            },
        ) {
            Ok(corridor) => corridor,
            Err(_error) if grade_failure.is_some() => {
                ensure_route_not_cancelled(cancelled)?;
                return Err(NavigationError::NoRoute {
                    detail: grade_failure.unwrap(),
                }
                .into());
            }
            Err(error) => return Err(error),
        };
        crate::timing::corridor(corridor.len());
        ensure_route_not_cancelled(cancelled)?;
        match corridor_surface_route(
            tiles,
            graph.edges(),
            &corridor,
            start.1,
            end.1,
            tuning.terrain_sample_spacing_yards,
            cancelled,
        ) {
            Ok(route) => {
                tracing::debug!(
                    corridor_polygons = corridor.len(),
                    execution_points = route.len(),
                    grade_alternate_attempt = attempt,
                    "built collision-constrained navigation corridor"
                );
                if capture {
                    *trace = Some(RouteBuildTrace::graph(corridor, graph.edges()));
                }
                return Ok(route);
            }
            Err(error) => {
                let Some(violation) = error.downcast_ref::<RouteGradeViolation>() else {
                    return Err(error);
                };
                grade_failure = Some(violation.to_string());
                if attempt == 3 {
                    break;
                }
                // If the steep detail is within a polygon, first retry a
                // different portal to that polygon. If a subsequent attempt
                // still fails inside the same polygon, exclude all incoming
                // edges to that polygon in this request-local search so A*
                // routes around the bad internal seam without relaxing the
                // baked grade limit.
                if violation.from_polygon == violation.to_polygon
                    && attempt >= 1
                    && violation.to_polygon != start.0
                    && violation.to_polygon != end.0
                {
                    let mut added = false;
                    for (&from_poly, edges) in graph.edges() {
                        if edges.iter().any(|e| e.to == violation.to_polygon) {
                            added |= excluded.insert((from_poly, violation.to_polygon));
                        }
                    }
                    if added {
                        tracing::debug!(
                            polygon = ?violation.to_polygon,
                            attempt,
                            "excluding polygon with repeated internal grade failure for alternate corridor"
                        );
                        continue;
                    }
                    break;
                }
                let edge = corridor
                    .windows(2)
                    .find(|pair| {
                        pair[0] == violation.from_polygon && pair[1] == violation.to_polygon
                    })
                    .map(|pair| (pair[0], pair[1]))
                    .or_else(|| {
                        corridor
                            .iter()
                            .position(|p| *p == violation.to_polygon)
                            .and_then(|index| {
                                if index > 0 {
                                    Some((corridor[index - 1], corridor[index]))
                                } else if corridor.len() > 1 {
                                    Some((corridor[0], corridor[1]))
                                } else {
                                    None
                                }
                            })
                    });
                if !edge.is_some_and(|edge| excluded.insert(edge)) {
                    break;
                }
                tracing::debug!(
                    ?edge,
                    attempt,
                    "retrying a local alternate corridor after grade rejection"
                );
            }
        }
    }
    Err(NavigationError::NoRoute {
        detail: grade_failure.unwrap_or_else(|| "no grade-valid connected route".into()),
    }
    .into())
}

/// When ordinary ground polygons are disconnected, an extracted Detour
/// off-mesh connection may describe the real transition between the two
/// surfaces (for example an area-trigger teleporter). The local movement
/// executor cannot safely synthesize the off-mesh traversal itself. Route only
/// to a connection entry whose exit is proven to reach the requested
/// destination. The server must then produce an authoritative position change;
/// if the caller is already at that entry and no transition occurred, fail
/// closed instead of looping or walking a fabricated vertical edge.
fn route_to_off_mesh_transition_entry(
    tiles: &[DetourTile],
    graph: &RouteGraph,
    endpoints: ((PolygonRef, DetourPoint), (PolygonRef, DetourPoint)),
    allow_water: bool,
    max_visited: usize,
    tuning: &NavigationTuning,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<DetourPoint>>> {
    const ENTRY_REACHED_YARDS: f32 = 1.0;
    let (start, end) = endpoints;
    let mut best: Option<(f32, Vec<DetourPoint>, u32, DetourPoint, DetourPoint)> = None;
    let mut start_corridors: HashMap<PolygonRef, Option<Vec<PolygonRef>>> = HashMap::new();
    let mut exits_reaching_end: HashMap<PolygonRef, bool> = HashMap::new();

    for tile in tiles {
        for connection in &tile.off_mesh_connections {
            ensure_route_not_cancelled(cancelled)?;
            let mut directions = vec![(connection.start, connection.end)];
            if connection.bidirectional {
                directions.push((connection.end, connection.start));
            }
            for (entry_point, exit_point) in directions {
                // Match normal off-mesh graph construction. The fallback may
                // snap only within the connection's own activation radius;
                // the wider generic nearest-poly tolerance would weaken the
                // transition geometry proof.
                let horizontal_extent = connection.radius.max(PORTAL_EPSILON);
                let Some(entry) = nearest_loaded_polygon_with_extents(
                    tiles,
                    entry_point,
                    horizontal_extent,
                    tuning.nearest_vertical_yards,
                    allow_water,
                ) else {
                    continue;
                };
                let Some(exit) = nearest_loaded_polygon_with_extents(
                    tiles,
                    exit_point,
                    horizontal_extent,
                    tuning.nearest_vertical_yards,
                    allow_water,
                ) else {
                    continue;
                };

                // Reject impossible ordinary halves before starting either A*.
                // Connected components are computed once with the graph and
                // make repeated disconnected off-mesh probes constant-time.
                if !graph.same_component(start.0, entry.0) || !graph.same_component(exit.0, end.0) {
                    continue;
                }

                // Both ordinary halves must be independently reachable. Cache
                // those bounded A* results because many extracted connections
                // can share the same entry/exit polygons.
                let start_corridor = start_corridors
                    .entry(entry.0)
                    .or_insert_with(|| {
                        find_loaded_path(
                            tiles,
                            graph.edges(),
                            start.0,
                            entry.0,
                            max_visited,
                            cancelled,
                        )
                        .ok()
                    })
                    .clone();
                let Some(start_corridor) = start_corridor else {
                    continue;
                };
                let exit_reaches_end = *exits_reaching_end.entry(exit.0).or_insert_with(|| {
                    find_loaded_path(tiles, graph.edges(), exit.0, end.0, max_visited, cancelled)
                        .is_ok()
                });
                if !exit_reaches_end {
                    continue;
                }

                let entry_distance = (entry.1.x - start.1.x).hypot(entry.1.z - start.1.z);
                if entry_distance <= connection.radius.max(ENTRY_REACHED_YARDS) {
                    tracing::warn!(
                        off_mesh_user_id = connection.user_id,
                        entry_distance,
                        "navigation reached a required off-mesh transition entry but the server did not move the character to the exit surface"
                    );
                    continue;
                }

                let route = match connected_direct_surface_route(
                    tiles,
                    graph.edges(),
                    start,
                    entry,
                    tuning.terrain_sample_spacing_yards,
                    cancelled,
                )? {
                    Some(route) => route,
                    None => match corridor_surface_route(
                        tiles,
                        graph.edges(),
                        &start_corridor,
                        start.1,
                        entry.1,
                        tuning.terrain_sample_spacing_yards,
                        cancelled,
                    ) {
                        Ok(route) => route,
                        Err(_) => continue,
                    },
                };
                let route_length = route
                    .windows(2)
                    .map(|pair| (pair[1].x - pair[0].x).hypot(pair[1].z - pair[0].z))
                    .sum::<f32>();
                if best
                    .as_ref()
                    .is_none_or(|(best_length, _, _, _, _)| route_length < *best_length)
                {
                    best = Some((
                        route_length,
                        route,
                        connection.user_id,
                        entry_point,
                        exit_point,
                    ));
                }
            }
        }
    }

    let Some((route_length, route, user_id, entry, exit)) = best else {
        return Ok(None);
    };
    let entry_wow = entry.to_wow();
    let exit_wow = exit.to_wow();
    tracing::info!(
        off_mesh_user_id = user_id,
        route_yards = route_length,
        route_yards_basis = "planar_yards",
        entry_x = entry_wow.0,
        entry_y = entry_wow.1,
        entry_z = entry_wow.2,
        exit_x = exit_wow.0,
        exit_y = exit_wow.1,
        exit_z = exit_wow.2,
        "ground route is disconnected; routing only to a proven off-mesh transition entry and waiting for server-owned traversal"
    );
    Ok(Some(route))
}

/// Try the literal start-to-end line before invoking A*.  A* operates on
/// polygon-center costs, which can choose a needlessly long corridor even when
/// the requested line crosses a simple chain of adjacent walkable polygons.
///
/// This is not an unvalidated XYZ shortcut: every half-yard sample must remain
/// on the current polygon or one of its graph-connected neighbors, and large
/// vertical layer changes are rejected.  If any sample cannot be proven to be
/// on that connected walkable surface, normal A* corridor routing takes over.
/// A particular checked candidate chord crosses an unsupported grade.
/// Retain the local polygon identity only for a bounded, request-local
/// alternate-corridor search; never mutate the shared graph/tile cache.
#[derive(Debug)]
struct RouteGradeViolation {
    from_polygon: PolygonRef,
    to_polygon: PolygonRef,
    from: DetourPoint,
    to: DetourPoint,
}

impl std::fmt::Display for RouteGradeViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "dense connected route grade exceeds the baked agent limit at {:?} -> {:?} ({:?} -> {:?})",
            self.from.to_wow(),
            self.to.to_wow(),
            self.from_polygon,
            self.to_polygon
        )
    }
}
impl std::error::Error for RouteGradeViolation {}

fn route_grade_supported(
    from: DetourPoint,
    to: DetourPoint,
    previous: crate::vmap::GroundAgent,
    next: crate::vmap::GroundAgent,
) -> bool {
    let run = (to.x - from.x).hypot(to.z - from.z);
    if run <= 0.001 {
        return (to.y - from.y).abs() <= PORTAL_EPSILON;
    }
    let agent = previous.merge(next);
    agent.supports_grade(from.world_point(), to.world_point())
}

/// When a direct line inside a single polygon hits an internal detail-mesh
/// grade spike, try a bounded two-segment lateral detour through points on
/// that same polygon. Both halves pass the exact same `route_grade_supported`
/// check via `append_polygon_surface_segment`.
fn try_lateral_polygon_detour(
    tiles: &[DetourTile],
    polygon: PolygonRef,
    start: DetourPoint,
    end: DetourPoint,
    sample_spacing: f32,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<DetourPoint>>> {
    let dx = end.x - start.x;
    let dz = end.z - start.z;
    let chord = dx.hypot(dz);
    if !chord.is_finite() || chord <= 0.1 {
        return Ok(None);
    }
    let nx = -dz / chord;
    let nz = dx / chord;
    let mid_x = (start.x + end.x) * 0.5;
    let mid_y = (start.y + end.y) * 0.5;
    let mid_z = (start.z + end.z) * 0.5;
    for offset in [0.75_f32, -0.75, 1.5, -1.5, 2.5, -2.5] {
        ensure_route_not_cancelled(cancelled)?;
        let probe = DetourPoint {
            x: mid_x + nx * offset,
            y: mid_y,
            z: mid_z + nz * offset,
        };
        let Ok(mid) = surface_point_in_polygon(tiles, polygon, probe) else {
            continue;
        };
        if (mid.x - probe.x).hypot(mid.z - probe.z) > 0.15 {
            continue;
        }
        let mut route = vec![start];
        if append_polygon_surface_segment(tiles, polygon, start, mid, sample_spacing, &mut route)
            .is_ok()
            && append_polygon_surface_segment(tiles, polygon, mid, end, sample_spacing, &mut route)
                .is_ok()
            && route.len() >= 2
        {
            return Ok(Some(route));
        }
    }
    Ok(None)
}

pub(super) fn connected_direct_surface_route(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    start: (PolygonRef, DetourPoint),
    end: (PolygonRef, DetourPoint),
    sample_spacing: f32,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<Vec<DetourPoint>>> {
    connected_direct_surface_route_observed(
        tiles,
        graph,
        start,
        end,
        sample_spacing,
        cancelled,
        None,
    )
}

fn connected_direct_surface_route_observed(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    start: (PolygonRef, DetourPoint),
    end: (PolygonRef, DetourPoint),
    sample_spacing: f32,
    cancelled: &(dyn Fn() -> bool + Sync),
    mut trace: Option<&mut RouteBuildTrace>,
) -> Result<Option<Vec<DetourPoint>>> {
    const HORIZONTAL_EPSILON: f32 = 0.08;
    const MAX_SAMPLE_VERTICAL_DELTA_YARDS: f32 = 1.5;

    let distance = (end.1.x - start.1.x).hypot(end.1.z - start.1.z);
    if distance <= 0.01 {
        return Ok(
            (start.0 == end.0 && (start.1.y - end.1.y).abs() <= 0.01).then(|| vec![start.1, end.1])
        );
    }
    let spacing = sample_spacing.clamp(
        super::vision::CONNECTED_SURFACE_SAMPLE_YARDS,
        super::vision::CONNECTED_SURFACE_SAMPLE_YARDS,
    );
    let steps = (distance / spacing).ceil().max(1.0) as usize;
    let mut route = Vec::with_capacity(steps + 1);
    route.push(start.1);
    let mut polygon = start.0;

    for step in 1..=steps {
        ensure_route_not_cancelled(cancelled)?;
        let ratio = step as f32 / steps as f32;
        let raw = DetourPoint {
            x: start.1.x + (end.1.x - start.1.x) * ratio,
            y: start.1.y + (end.1.y - start.1.y) * ratio,
            z: start.1.z + (end.1.z - start.1.z) * ratio,
        };
        let Some(previous) = route.last().copied() else {
            return Ok(None);
        };

        let mut candidates =
            Vec::with_capacity(1 + graph.get(&polygon).map_or(0, |edges| edges.len()));
        candidates.push(polygon);
        for edge in graph.get(&polygon).into_iter().flatten() {
            if !candidates.contains(&edge.to) {
                candidates.push(edge.to);
            }
        }

        let mut best: Option<(f32, f32, PolygonRef, DetourPoint)> = None;
        for candidate_polygon in candidates {
            if candidate_polygon != polygon
                && !graph.get(&polygon).into_iter().flatten().any(|edge| {
                    edge.to == candidate_polygon && crosses_portal(previous, raw, edge.portal)
                })
            {
                continue;
            }
            let Some(tile) = tiles.get(candidate_polygon.tile) else {
                continue;
            };
            let Some(surface) = tile.closest_point_on_polygon(candidate_polygon.polygon, raw)
            else {
                continue;
            };
            let horizontal = (surface.x - raw.x).hypot(surface.z - raw.z);
            if horizontal > HORIZONTAL_EPSILON {
                continue;
            }
            let vertical_step = (surface.y - previous.y).abs();
            if vertical_step > MAX_SAMPLE_VERTICAL_DELTA_YARDS {
                continue;
            }
            let Some(previous_agent) = tiles
                .get(polygon.tile)
                .and_then(|tile| crate::vmap::GroundAgent::from_header(&tile.header))
            else {
                continue;
            };
            let Some(next_agent) = crate::vmap::GroundAgent::from_header(&tile.header) else {
                continue;
            };
            if !route_grade_supported(previous, surface, previous_agent, next_agent) {
                continue;
            }
            let expected_vertical = (surface.y - raw.y).abs();
            let score = horizontal * 10.0 + expected_vertical + vertical_step * 0.1;
            if best
                .as_ref()
                .is_none_or(|(best_score, _, _, _)| score < *best_score)
            {
                best = Some((score, horizontal, candidate_polygon, surface));
            }
        }

        let Some((_, _, next_polygon, surface)) = best else {
            return Ok(None);
        };
        if let Some(trace) = trace.as_deref_mut()
            && polygon != next_polygon
        {
            // Capture only a unique finite portal intersecting the chosen
            // supported source samples (not the raw XY request). This is
            // advisory; ambiguity is represented, never filled by a guess.
            let mut matching = graph.get(&polygon).into_iter().flatten().filter(|edge| {
                edge.to == next_polygon && crosses_portal(previous, surface, edge.portal)
            });
            let boundary = matching
                .next()
                .map(|edge| edge.portal)
                .filter(|_| matching.next().is_none());
            trace.nodes.push(next_polygon);
            trace.crossings.push(boundary);
            trace.sample_brackets.push(Some([previous, surface]));
        }
        polygon = next_polygon;
        if route.last().is_none_or(|last| {
            (last.x - surface.x).hypot(last.z - surface.z) > 0.01
                || (last.y - surface.y).abs() > 0.01
        }) {
            route.push(surface);
        }
    }

    let Some(last) = route.last().copied() else {
        return Ok(None);
    };
    // A close point on an overlapping floor is not proof that the route
    // actually crossed a portal into the destination polygon.
    if polygon != end.0
        || (last.x - end.1.x).hypot(last.z - end.1.z) > HORIZONTAL_EPSILON
        || (last.y - end.1.y).abs() > MAX_SAMPLE_VERTICAL_DELTA_YARDS
    {
        return Ok(None);
    }
    let Some(end_agent) = tiles
        .get(end.0.tile)
        .and_then(|tile| crate::vmap::GroundAgent::from_header(&tile.header))
    else {
        return Ok(None);
    };
    if !route_grade_supported(last, end.1, end_agent, end_agent) {
        return Ok(None);
    }
    if route.len() < 2 {
        route.push(end.1);
    } else {
        // Endpoint normalization must not introduce a vertical snap.
        if !route_grade_supported(route[route.len() - 2], end.1, end_agent, end_agent) {
            return Ok(None);
        }
        *route.last_mut().unwrap() = end.1;
    }
    Ok(Some(route))
}

/// Build an executable surface route through the Detour polygon corridor.
///
/// A* returns a polygon corridor, not a player movement spline. Walking through
/// every portal midpoint is collision-safe but creates a saw-tooth path through
/// triangular navmesh polygons, which makes the character weave, circle, and
/// sometimes briefly move away from its actual destination.
///
/// Use the standard funnel/string-pull over the exact corridor portals to pick
/// only the necessary corners, then densely validate and project every segment
/// back onto the polygons in the original corridor. If a shortcut cannot be
/// validated, fall back to the slower portal-midpoint corridor rather than
/// executing an ungrounded chord or discarding an otherwise valid A* path.
pub(super) fn corridor_surface_route(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    corridor: &[PolygonRef],
    start: DetourPoint,
    end: DetourPoint,
    sample_spacing: f32,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<DetourPoint>> {
    match funnel_corridor_surface_route(
        tiles,
        graph,
        corridor,
        [start, end],
        sample_spacing,
        true,
        cancelled,
    ) {
        Ok(route) => Ok(route),
        Err(rounded_error) => {
            ensure_route_not_cancelled(cancelled)?;
            tracing::debug!(
                %rounded_error,
                corridor_polygons = corridor.len(),
                "rounded funnel route did not fit the corridor; retrying exact Detour corners"
            );
            match funnel_corridor_surface_route(
                tiles,
                graph,
                corridor,
                [start, end],
                sample_spacing,
                false,
                cancelled,
            ) {
                Ok(route) => Ok(route),
                Err(error) => {
                    ensure_route_not_cancelled(cancelled)?;
                    if corridor.len() >= 8
                        && let Ok(segmented) = segmented_funnel_corridor_surface_route(
                            tiles,
                            graph,
                            corridor,
                            start,
                            end,
                            sample_spacing,
                            cancelled,
                            0,
                        )
                        && validate_corridor_order(tiles, graph, corridor, &segmented).is_ok()
                    {
                        tracing::debug!(
                            %error,
                            corridor_polygons = corridor.len(),
                            execution_points = segmented.len(),
                            "funnel route failed at a local seam; kept straight funnel segments around midpoint fallback"
                        );
                        return Ok(segmented);
                    }
                    ensure_route_not_cancelled(cancelled)?;
                    let fallback = corridor_midpoint_surface_route(
                        tiles,
                        graph,
                        corridor,
                        start,
                        end,
                        sample_spacing,
                        cancelled,
                    );
                    if fallback.is_ok() {
                        tracing::debug!(
                            %error,
                            corridor_polygons = corridor.len(),
                            "funnel route validation failed; using collision-safe polygon corridor"
                        );
                    } else {
                        tracing::warn!(
                            %error,
                            corridor_polygons = corridor.len(),
                            "funnel route validation and collision-safe fallback both failed"
                        );
                    }
                    fallback
                }
            }
        }
    }
}

pub(super) fn funnel_corridor_surface_route(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    corridor: &[PolygonRef],
    [start, end]: [DetourPoint; 2],
    sample_spacing: f32,
    round_corners: bool,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<DetourPoint>> {
    ensure_route_not_cancelled(cancelled)?;
    let first = *corridor.first().context("navigation corridor is empty")?;
    let last = *corridor.last().context("navigation corridor is empty")?;
    let start = surface_point_in_polygon(tiles, first, start)?;
    let end = surface_point_in_polygon(tiles, last, end)?;

    let mut portals = Vec::with_capacity(corridor.len() + 1);
    portals.push([start, start]);
    for pair in corridor.windows(2) {
        let from = pair[0];
        let to = pair[1];
        let edge = graph
            .get(&from)
            .and_then(|edges| edges.iter().find(|edge| edge.to == to))
            .context("navigation corridor portal is missing")?;
        portals.push(oriented_portal(tiles, from, to, edge.portal)?);
    }
    portals.push([end, end]);

    let corners = crate::timing::measure(|t| &mut t.smoothing_us, || string_pull(&portals));
    if corners.len() < 2 {
        return Err(NavigationError::NoRoute {
            detail: "navigation corridor funnel produced no traversable segment".into(),
        }
        .into());
    }

    // Detour's funnel is intentionally exact: when the corridor pinches, a
    // straight path can touch a portal endpoint. That is mathematically valid,
    // but a player following the result looks robotic because the path makes a
    // hard pivot at one navmesh vertex. Cut those pivots into short, bounded
    // quadratic arcs. Every resulting chord is still projected and validated
    // against the original A* corridor below, so this cannot create an
    // ungrounded shortcut through geometry.
    let steering_points = if round_corners {
        crate::timing::measure(|t| &mut t.smoothing_us, || rounded_funnel_points(&corners))
    } else {
        corners.clone()
    };

    // Half-yard validation keeps every line segment close to the eroded Detour
    // walkable surface while still producing a small, cheap execution deque.
    const MAX_EXECUTION_SAMPLE_YARDS: f32 = 0.5;
    let spacing = sample_spacing.clamp(0.25, MAX_EXECUTION_SAMPLE_YARDS);

    let mut route = Vec::new();
    let first_surface = corridor_surface_at_point(tiles, corridor, steering_points[0])
        .context("navigation corridor start is outside its polygon corridor")?;
    route.push(first_surface);

    for pair in steering_points.windows(2) {
        append_corridor_surface_segment(
            tiles, corridor, pair[0], pair[1], spacing, &mut route, cancelled,
        )?;
    }
    validate_corridor_order(tiles, graph, corridor, &route)?;

    if route.len() < 2 {
        return Err(NavigationError::NoRoute {
            detail: "navigation corridor produced an empty execution route".into(),
        }
        .into());
    }

    let direct = (end.x - start.x).hypot(end.z - start.z);
    let length = route
        .windows(2)
        .map(|pair| (pair[1].x - pair[0].x).hypot(pair[1].z - pair[0].z))
        .sum::<f32>();
    tracing::debug!(
        corridor_polygons = corridor.len(),
        funnel_corners = corners.len(),
        steering_points = steering_points.len(),
        rounded_corners = round_corners,
        execution_points = route.len(),
        direct_yards = direct,
        route_yards = length,
        route_yards_basis = "planar_yards",
        direct_yards_basis = "planar_yards",
        "built funnel-smoothed collision-constrained navigation corridor"
    );

    Ok(route)
}

// Drop only intermediate points on a straight 3D segment. In particular,
// an extra portal near a bend must not artificially limit the turn radius.
// Keep vertical transitions, changes in grade and reversals. Both callers
// still sample the resulting chords and verify polygon traversal.
fn straight_run_corners(corners: &[DetourPoint]) -> Vec<DetourPoint> {
    if corners.len() <= 2 {
        return corners.to_vec();
    }
    let mut result = Vec::with_capacity(corners.len());
    result.push(corners[0]);
    for triple in corners.windows(3) {
        let [a, b, c] = [triple[0], triple[1], triple[2]];
        // Widen before subtraction to preserve small offsets at map scale.
        let delta = |u: f32, v: f32| f64::from(v) - f64::from(u);
        let (dx, dy, dz) = (delta(a.x, b.x), delta(a.y, b.y), delta(a.z, b.z));
        let (ex, ey, ez) = (delta(b.x, c.x), delta(b.y, c.y), delta(b.z, c.z));
        if dx * ex + dz * ez > 0.0 && dx * ez == dz * ex && dx * ey == dy * ex && dz * ey == dy * ez
        {
            continue;
        }
        result.push(b);
    }
    result.push(corners[corners.len() - 1]);
    result
}

#[test]
fn straight_runs_keep_grade_changes_reversals_and_stacked_floors() {
    let point = |x, y| DetourPoint { x, y, z: 0.0 };
    let a = point(0.0, 0.0);
    let b = point(1.0, 0.5);
    let c = point(2.0, 1.0);
    let d = point(3.0, 1.5);
    assert_eq!(rounded_funnel_points(&[a, b, c, d]), [a, d]);
    for route in [
        [a, b, a],
        [a, c, b],
        [a, b, point(2.0, 2.0)],
        [a, point(0.0, 6.5), c],
    ] {
        assert_eq!(straight_run_corners(&route), route);
    }
}

/// Convert exact funnel corners into a short corner-cutting polyline.
///
/// The control point remains the original Detour corner, but the emitted path
/// does not normally touch it. A quadratic Bezier approaches and leaves the
/// corner over a radius scaled to the adjacent segment lengths. The caller
/// still validates every chord against the original polygon corridor.
pub(super) fn rounded_funnel_points(corners: &[DetourPoint]) -> Vec<DetourPoint> {
    const MAX_CORNER_RADIUS_YARDS: f32 = 1.35;
    const MIN_CORNER_RADIUS_YARDS: f32 = 0.30;
    const MAX_RADIUS_SEGMENT_FRACTION: f32 = 0.30;
    const CURVE_SAMPLE_YARDS: f32 = 0.35;
    const MIN_TURN_RADIANS: f32 = 8.0 * std::f32::consts::PI / 180.0;

    let corners = straight_run_corners(corners);
    if corners.len() <= 2 {
        return corners;
    }
    let mut points = Vec::with_capacity(corners.len() * 3);
    points.push(corners[0]);

    for index in 1..corners.len() - 1 {
        let previous = corners[index - 1];
        let corner = corners[index];
        let next = corners[index + 1];
        let incoming_x = corner.x - previous.x;
        let incoming_z = corner.z - previous.z;
        let outgoing_x = next.x - corner.x;
        let outgoing_z = next.z - corner.z;
        let incoming_len = incoming_x.hypot(incoming_z);
        let outgoing_len = outgoing_x.hypot(outgoing_z);
        if incoming_len <= 0.01 || outgoing_len <= 0.01 {
            push_distinct_point(&mut points, corner);
            continue;
        }

        let in_x = incoming_x / incoming_len;
        let in_z = incoming_z / incoming_len;
        let out_x = outgoing_x / outgoing_len;
        let out_z = outgoing_z / outgoing_len;
        let dot = (in_x * out_x + in_z * out_z).clamp(-1.0, 1.0);
        let turn = dot.acos();
        if turn < MIN_TURN_RADIANS {
            push_distinct_point(&mut points, corner);
            continue;
        }

        let radius = MAX_CORNER_RADIUS_YARDS
            .min(incoming_len * MAX_RADIUS_SEGMENT_FRACTION)
            .min(outgoing_len * MAX_RADIUS_SEGMENT_FRACTION);
        if radius < MIN_CORNER_RADIUS_YARDS {
            push_distinct_point(&mut points, corner);
            continue;
        }

        let entry = DetourPoint {
            x: corner.x - in_x * radius,
            y: corner.y + (previous.y - corner.y) * (radius / incoming_len),
            z: corner.z - in_z * radius,
        };
        let exit = DetourPoint {
            x: corner.x + out_x * radius,
            y: corner.y + (next.y - corner.y) * (radius / outgoing_len),
            z: corner.z + out_z * radius,
        };
        push_distinct_point(&mut points, entry);

        let approximate_curve_length = (entry.x - corner.x).hypot(entry.z - corner.z)
            + (exit.x - corner.x).hypot(exit.z - corner.z);
        let samples = (approximate_curve_length / CURVE_SAMPLE_YARDS)
            .ceil()
            .max(2.0) as usize;
        for sample in 1..samples {
            let t = sample as f32 / samples as f32;
            let one_minus_t = 1.0 - t;
            let point = DetourPoint {
                x: one_minus_t * one_minus_t * entry.x
                    + 2.0 * one_minus_t * t * corner.x
                    + t * t * exit.x,
                y: one_minus_t * one_minus_t * entry.y
                    + 2.0 * one_minus_t * t * corner.y
                    + t * t * exit.y,
                z: one_minus_t * one_minus_t * entry.z
                    + 2.0 * one_minus_t * t * corner.z
                    + t * t * exit.z,
            };
            push_distinct_point(&mut points, point);
        }
        push_distinct_point(&mut points, exit);
    }

    push_distinct_point(&mut points, *corners.last().expect("non-empty corners"));
    points
}

pub(super) fn push_distinct_point(points: &mut Vec<DetourPoint>, point: DetourPoint) {
    if points.last().is_none_or(|last| !near_point(*last, point)) {
        points.push(point);
    }
}

fn shared_portal_midpoint(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    from: PolygonRef,
    to: PolygonRef,
) -> Result<DetourPoint> {
    let edge = graph
        .get(&from)
        .and_then(|edges| edges.iter().find(|edge| edge.to == to))
        .context("navigation corridor portal is missing")?;
    let midpoint = portal_midpoint(edge.portal);
    surface_point_in_polygon(tiles, from, midpoint)
}

fn shared_portal_candidates(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    from: PolygonRef,
    to: PolygonRef,
) -> Result<Vec<DetourPoint>> {
    let edge = graph
        .get(&from)
        .and_then(|edges| edges.iter().find(|edge| edge.to == to))
        .context("navigation corridor portal is missing")?;
    let [left, right] = edge.portal;
    let mut points = Vec::with_capacity(5);
    for t in [0.5_f32, 0.35, 0.65, 0.2, 0.8] {
        let sample = DetourPoint {
            x: left.x + (right.x - left.x) * t,
            y: left.y + (right.y - left.y) * t,
            z: left.z + (right.z - left.z) * t,
        };
        if let Ok(projected) = surface_point_in_polygon(tiles, from, sample) {
            points.push(projected);
        }
    }
    if points.is_empty() {
        points.push(surface_point_in_polygon(
            tiles,
            from,
            portal_midpoint(edge.portal),
        )?);
    }
    Ok(points)
}

/// Divide a corridor that failed whole-corridor string-pulling so clean
/// spans keep straight Detour funnel segments and only the small slice
/// containing the bad seam drops to the portal-midpoint fallback.
#[allow(clippy::too_many_arguments)]
fn segmented_funnel_corridor_surface_route(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    corridor: &[PolygonRef],
    start: DetourPoint,
    end: DetourPoint,
    sample_spacing: f32,
    cancelled: &(dyn Fn() -> bool + Sync),
    depth: u8,
) -> Result<Vec<DetourPoint>> {
    ensure_route_not_cancelled(cancelled)?;
    if depth > 0
        && let Ok(route) = funnel_corridor_surface_route(
            tiles,
            graph,
            corridor,
            [start, end],
            sample_spacing,
            false,
            cancelled,
        )
    {
        return Ok(route);
    }
    ensure_route_not_cancelled(cancelled)?;
    if corridor.len() < 8 || depth >= 4 {
        return corridor_midpoint_surface_route(
            tiles,
            graph,
            corridor,
            start,
            end,
            sample_spacing,
            cancelled,
        );
    }
    let mid = corridor.len() / 2;
    let seam_left = shared_portal_midpoint(tiles, graph, corridor[mid - 1], corridor[mid])?;
    let seam_right = surface_point_in_polygon(tiles, corridor[mid], seam_left)?;
    let mut left = segmented_funnel_corridor_surface_route(
        tiles,
        graph,
        &corridor[..=mid],
        start,
        seam_right,
        sample_spacing,
        cancelled,
        depth + 1,
    )?;
    let right = segmented_funnel_corridor_surface_route(
        tiles,
        graph,
        &corridor[mid..],
        seam_right,
        end,
        sample_spacing,
        cancelled,
        depth + 1,
    )?;
    left.extend(right.into_iter().skip(1));
    collapse_exact_point_loops(&mut left, None);
    Ok(left)
}

/// Remove exact closed loops (`P -> ... -> P`) emitted when adjacent portals
/// clamp to the same vertex. Every retained edge is an original route segment.
fn collapse_exact_point_loops(
    route: &mut Vec<DetourPoint>,
    mut sample_polygons: Option<&mut Vec<usize>>,
) {
    let key = |p: DetourPoint| [p.x, p.y, p.z].map(|v| if v == 0.0 { 0 } else { v.to_bits() });
    let mut seen: HashMap<[u32; 3], usize> = HashMap::new();
    let mut out_pts: Vec<DetourPoint> = Vec::with_capacity(route.len());
    let mut out_polys: Vec<usize> = sample_polygons
        .as_ref()
        .map_or_else(Vec::new, |p| Vec::with_capacity(p.len()));
    let polys = sample_polygons
        .as_deref_mut()
        .map(std::mem::take)
        .unwrap_or_default();
    let mut poly_iter = polys.into_iter();
    for point in route.drain(..) {
        let poly = poly_iter.next();
        if out_pts.last().copied() == Some(point) {
            continue;
        }
        let k = key(point);
        if let Some(&prev_idx) = seen.get(&k) {
            for removed in out_pts.drain(prev_idx + 1..) {
                seen.remove(&key(removed));
            }
            if let Some(poly) = poly {
                out_polys.truncate(prev_idx + 1);
                out_polys[prev_idx] = poly;
            }
            continue;
        }
        seen.insert(k, out_pts.len());
        out_pts.push(point);
        if let Some(poly) = poly {
            out_polys.push(poly);
        }
    }
    *route = out_pts;
    if let Some(target) = sample_polygons {
        *target = out_polys;
    }
}

pub(super) fn corridor_midpoint_surface_route(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    corridor: &[PolygonRef],
    start: DetourPoint,
    end: DetourPoint,
    sample_spacing: f32,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<DetourPoint>> {
    let first = *corridor.first().context("navigation corridor is empty")?;
    let mut route = Vec::new();
    let mut current = surface_point_in_polygon(tiles, first, start)?;
    route.push(current);
    let mut sample_polygons = vec![0];
    let mut steering_corners = vec![current];

    for (index, polygon) in corridor.iter().copied().enumerate() {
        current = surface_point_in_polygon(tiles, polygon, current)?;
        if let Some(last) = route.last().copied()
            && (last.x - current.x).abs() <= PORTAL_EPSILON
            && (last.z - current.z).abs() <= PORTAL_EPSILON
            && (last.y - current.y).abs()
                <= tiles[polygon.tile].header.walkable_climb + PORTAL_EPSILON
        {
            if let Some(before) = route
                .len()
                .checked_sub(2)
                .and_then(|i| route.get(i).copied())
                && (last.y - current.y).abs() > PORTAL_EPSILON
            {
                let previous_polygon = corridor[sample_polygons[route.len() - 2]];
                let previous_agent =
                    crate::vmap::GroundAgent::from_header(&tiles[previous_polygon.tile].header)
                        .context("portal previous grade is unavailable")?;
                let agent = crate::vmap::GroundAgent::from_header(&tiles[polygon.tile].header)
                    .context("portal grade is unavailable")?;
                if !route_grade_supported(before, current, previous_agent, agent) {
                    return Err(RouteGradeViolation {
                        from_polygon: previous_polygon,
                        to_polygon: polygon,
                        from: before,
                        to: current,
                    }
                    .into());
                }
            }
            route.last_mut().unwrap().y = current.y;
            if let Some(last_polygon) = sample_polygons.last_mut() {
                *last_polygon = index;
            }
        }

        let targets = if let Some(next) = corridor.get(index + 1).copied() {
            shared_portal_candidates(tiles, graph, polygon, next)?
        } else {
            vec![surface_point_in_polygon(tiles, polygon, end)?]
        };

        let saved_len = route.len();
        let mut chosen_target = None;
        let mut last_error = None;
        for candidate in targets {
            route.truncate(saved_len);
            match append_polygon_surface_segment_or_detour(
                tiles,
                polygon,
                current,
                candidate,
                sample_spacing,
                &mut route,
                cancelled,
            ) {
                Ok(()) => {
                    chosen_target = Some(candidate);
                    break;
                }
                Err(error) => {
                    let grade_error = error.downcast_ref::<RouteGradeViolation>().is_some();
                    last_error = Some(error);
                    if !grade_error {
                        break;
                    }
                }
            }
        }
        let target = match chosen_target {
            Some(target) => target,
            None => {
                return Err(last_error.unwrap_or_else(|| {
                    anyhow::anyhow!("navigation corridor portal has no valid path")
                }));
            }
        };
        sample_polygons.resize(route.len(), index);
        current = target;
        push_distinct_point(&mut steering_corners, target);
    }

    if route.len() < 2 {
        route.push(surface_point_in_polygon(tiles, first, end)?);
    }
    collapse_exact_point_loops(&mut route, Some(&mut sample_polygons));

    // The portal-midpoint route is our conservative fallback when the standard
    // funnel cannot fit the corridor. It is safe but can look mechanically
    // angular. Round those interior midpoint corners, then accept the smoother
    // version only if every dense chord still resolves to the original A*
    // corridor. Any questionable corner keeps the exact conservative route.
    let rounded = crate::timing::measure(
        |t| &mut t.smoothing_us,
        || rounded_funnel_points(&steering_corners),
    );
    if rounded.len() >= 2 {
        let spacing = sample_spacing.clamp(0.25, 0.5);
        let mut smoothed = Vec::new();
        if let Some(first_point) = rounded.first().copied()
            && let Some(first_surface) = corridor_surface_at_point(tiles, corridor, first_point)
        {
            smoothed.push(first_surface);
            let mut valid = true;
            for pair in rounded.windows(2) {
                if let Err(error) = append_corridor_surface_segment(
                    tiles,
                    corridor,
                    pair[0],
                    pair[1],
                    spacing,
                    &mut smoothed,
                    cancelled,
                ) {
                    ensure_route_not_cancelled(cancelled)?;
                    tracing::debug!(
                        %error,
                        corridor_polygons = corridor.len(),
                        "rounded midpoint fallback left corridor; keeping conservative route"
                    );
                    valid = false;
                    break;
                }
            }
            if valid
                && smoothed.len() >= 2
                && validate_corridor_order(tiles, graph, corridor, &smoothed).is_ok()
            {
                tracing::info!(
                    corridor_polygons = corridor.len(),
                    steering_corners = steering_corners.len(),
                    execution_points = smoothed.len(),
                    "using rounded collision-safe polygon corridor fallback"
                );
                return Ok(smoothed);
            }
        }
    }

    if let Some((smoothed, patched_bends)) =
        smooth_local_corridor_zigzags(tiles, graph, corridor, &route, &sample_polygons, cancelled)?
    {
        tracing::info!(
            corridor_polygons = corridor.len(),
            execution_points = smoothed.len(),
            patched_bends,
            "smoothed local zigzags in collision-safe polygon corridor fallback"
        );
        return Ok(smoothed);
    }

    tracing::info!(
        corridor_polygons = corridor.len(),
        execution_points = route.len(),
        "using collision-safe unsmoothed corridor fallback"
    );
    Ok(route)
}

/// The whole-corridor passes can fail at one tight seam even when nearby
/// left-right bends are avoidable. In that case, replace only short local
/// zigzags whose original contiguous portal sequence and both endpoint
/// surfaces can be independently validated. Leave the rest of the proven
/// portal-midpoint route, including isolated turns, untouched.
fn smooth_local_corridor_zigzags(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    corridor: &[PolygonRef],
    route: &[DetourPoint],
    sample_polygons: &[usize],
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<(Vec<DetourPoint>, usize)>> {
    const MAX_BEND_PROBES: usize = 12;
    const MAX_LOCAL_POLYGONS: usize = 5;
    const MAX_CHORD_YARDS: f32 = 4.0;
    const MAX_ROUTE_WINDOW_YARDS: f32 = 7.0;
    const MAX_SAMPLE_HEIGHT_ERROR: f32 = 0.75;
    const PROBE_SPACING_YARDS: f32 = 0.25;

    if route.len() < 6 || route.len() != sample_polygons.len() {
        return Ok(None);
    }
    let turns: Vec<f32> = route
        .windows(3)
        .map(|w| signed_horizontal_turn(w[0], w[1], w[2]))
        .collect();
    let bends = bounded_opposing_bends(route, &turns, MAX_BEND_PROBES);
    let mut patches = connected_same_floor_hairpins(
        tiles,
        graph,
        corridor,
        route,
        sample_polygons,
        &turns,
        cancelled,
    )?;
    for bend in bends {
        ensure_route_not_cancelled(cancelled)?;
        let mut best = None;
        let mut best_gain = 15.0_f32;
        // Exactly 3 possible entry samples × 4 exit samples per bend, with
        // fixed caps on chord, path window, polygon slice, and dense samples.
        for first in bend.saturating_sub(3).max(1)..bend {
            for last in bend + 1..=(bend + 4).min(route.len() - 2) {
                if patches
                    .iter()
                    .any(|&(a, b, _)| first <= b + 1 && last + 1 >= a)
                {
                    continue;
                }
                let start = route[first];
                let end = route[last];
                let chord = (end.x - start.x).hypot(end.z - start.z);
                if !(0.25..=MAX_CHORD_YARDS).contains(&chord)
                    || route[first..=last]
                        .windows(2)
                        .map(|w| (w[1].x - w[0].x).hypot(w[1].z - w[0].z))
                        .sum::<f32>()
                        > MAX_ROUTE_WINDOW_YARDS
                {
                    continue;
                }
                let from_polygon = sample_polygons[first];
                let to_polygon = sample_polygons[last];
                if to_polygon < from_polygon || to_polygon - from_polygon >= MAX_LOCAL_POLYGONS {
                    continue;
                }
                let Some(local_corridor) = corridor.get(from_polygon..=to_polygon) else {
                    continue;
                };
                let old_peak = turns[first - 1..last]
                    .iter()
                    .map(|turn| turn.abs())
                    .fold(0., f32::max);
                let mut piece = vec![start];
                if append_corridor_surface_segment(
                    tiles,
                    local_corridor,
                    start,
                    end,
                    PROBE_SPACING_YARDS,
                    &mut piece,
                    cancelled,
                )
                .is_err()
                {
                    ensure_route_not_cancelled(cancelled)?;
                    continue;
                }
                let Some(projected_end) = piece.last_mut() else {
                    continue;
                };
                if (projected_end.x - end.x).hypot(projected_end.z - end.z) > 0.001
                    || (projected_end.y - end.y).abs() > 0.05
                {
                    continue;
                }
                // Retain the old endpoints exactly. Reject a shortcut that
                // leaves their gradual floor band, even if XY remains valid.
                *projected_end = end;
                let dx = end.x - start.x;
                let dz = end.z - start.z;
                if piece.len() < 2
                    || piece
                        .windows(2)
                        .any(|w| (w[1].y - w[0].y).abs() > MAX_SAMPLE_HEIGHT_ERROR)
                    || piece.iter().any(|point| {
                        let ratio = (((point.x - start.x) * dx + (point.z - start.z) * dz)
                            / (chord * chord))
                            .clamp(0., 1.);
                        (point.y - (start.y + ratio * (end.y - start.y))).abs()
                            > MAX_SAMPLE_HEIGHT_ERROR
                    })
                    || validate_corridor_order(tiles, graph, local_corridor, &piece).is_err()
                {
                    continue;
                }
                let comparison = std::iter::once(route[first - 1])
                    .chain(piece.iter().copied())
                    .chain(std::iter::once(route[last + 1]))
                    .collect::<Vec<_>>();
                let new_peak = comparison
                    .windows(3)
                    .map(|w| signed_horizontal_turn(w[0], w[1], w[2]).abs())
                    .fold(0., f32::max);
                let gain = old_peak - new_peak;
                if gain > best_gain {
                    best_gain = gain;
                    best = Some((first, last, piece));
                }
            }
        }
        if let Some(patch) = best {
            patches.push(patch);
        }
    }
    if patches.is_empty() {
        return Ok(None);
    }
    patches.sort_unstable_by_key(|(first, _, _)| *first);
    let mut smoothed = Vec::with_capacity(route.len());
    let mut cursor = 0;
    let patched_bends = patches.len();
    for (first, last, piece) in patches {
        smoothed.extend_from_slice(&route[cursor..first]);
        smoothed.extend(piece);
        cursor = last + 1;
    }
    smoothed.extend_from_slice(&route[cursor..]);
    Ok(Some((smoothed, patched_bends)))
}

type SurfacePatch = (usize, usize, Vec<DetourPoint>);

/// Some center-cost corridors walk past the same upper-floor landing twice.
/// Unlike a wider corner cut, bypassing one of those loops may need a
/// different polygon. Reuse the connected-surface validator, which samples
/// each chord and checks real portal crossings and endpoint polygon. This
/// extra fallback is reserved for same-floor, switchback-sized reversals;
/// necessary staircase/floor changes stay in the original corridor.
fn connected_same_floor_hairpins(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    corridor: &[PolygonRef],
    route: &[DetourPoint],
    sample_polygons: &[usize],
    turns: &[f32],
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<SurfacePatch>> {
    const MAX_HAIRPINS: usize = 4;
    const MAX_WINDOW_SAMPLES_PER_SIDE: usize = 8;
    const MAX_CHORD_YARDS: f32 = 8.0;
    const MAX_ORIGINAL_WINDOW_YARDS: f32 = 15.0;
    const MAX_ORIGINAL_HEIGHT_SPAN: f32 = 0.75;
    const MAX_ENDPOINT_HEIGHT_SPAN: f32 = 0.5;
    const MAX_FLOOR_ERROR: f32 = 0.75;
    const MIN_DISTANCE_GAIN: f32 = 1.0;
    const MIN_TURN_GAIN: f32 = 40.0;
    const MAX_NEW_TURN: f32 = 125.0;
    const SPACING_YARDS: f32 = 0.25;

    let bends = bounded_strongest_bends(turns, MAX_HAIRPINS, |bend, degrees| {
        degrees.abs() >= 140.0
            && (route[bend - 1].y - route[bend].y).abs() <= 0.25
            && (route[bend].y - route[bend + 1].y).abs() <= 0.25
    });
    let mut patches: Vec<SurfacePatch> = Vec::new();
    for bend in bends {
        let mut best = None;
        let mut best_gain = MIN_DISTANCE_GAIN;
        for first in bend.saturating_sub(MAX_WINDOW_SAMPLES_PER_SIDE)..bend {
            for last in bend + 1..=(bend + MAX_WINDOW_SAMPLES_PER_SIDE).min(route.len() - 2) {
                ensure_route_not_cancelled(cancelled)?;
                if patches.iter().any(|&(a, b, _)| first <= b && last >= a) {
                    continue;
                }
                let start = route[first];
                let end = route[last];
                let chord = (end.x - start.x).hypot(end.z - start.z);
                if !(0.25..=MAX_CHORD_YARDS).contains(&chord)
                    || (end.y - start.y).abs() > MAX_ENDPOINT_HEIGHT_SPAN
                    || route[first..=last].iter().any(|p| {
                        (p.y - start.y).abs().max((p.y - end.y).abs()) > MAX_ORIGINAL_HEIGHT_SPAN
                    })
                {
                    continue;
                }
                let length = route[first..=last]
                    .windows(2)
                    .map(|w| (w[1].x - w[0].x).hypot(w[1].z - w[0].z))
                    .sum::<f32>();
                let gain = length - chord;
                if length > MAX_ORIGINAL_WINDOW_YARDS || gain <= best_gain {
                    continue;
                }
                let old_peak = turns[first.saturating_sub(1)..last]
                    .iter()
                    .map(|t| t.abs())
                    .fold(0., f32::max);
                // A shorter chord isn't useful if it just moves the reversal
                // to one of the two joins. Check these before sampling too.
                let joins = first
                    .checked_sub(1)
                    .map(|before| signed_horizontal_turn(route[before], start, end).abs())
                    .unwrap_or_default()
                    .max(signed_horizontal_turn(start, end, route[last + 1]).abs());
                if joins > MAX_NEW_TURN || old_peak - joins < MIN_TURN_GAIN {
                    continue;
                }
                let Some(path) = connected_direct_surface_route(
                    tiles,
                    graph,
                    (corridor[sample_polygons[first]], start),
                    (corridor[sample_polygons[last]], end),
                    SPACING_YARDS,
                    cancelled,
                )?
                else {
                    continue;
                };
                if path
                    .iter()
                    .any(|p| (p.y - start.y).abs().max((p.y - end.y).abs()) > MAX_FLOOR_ERROR)
                    || path
                        .windows(2)
                        .any(|w| (w[1].y - w[0].y).abs() > MAX_FLOOR_ERROR)
                {
                    continue;
                }
                let comparison: Vec<_> = first
                    .checked_sub(1)
                    .map(|before| route[before])
                    .into_iter()
                    .chain(path.iter().copied())
                    .chain(std::iter::once(route[last + 1]))
                    .collect();
                let new_peak = comparison
                    .windows(3)
                    .map(|w| signed_horizontal_turn(w[0], w[1], w[2]).abs())
                    .fold(0., f32::max);
                let measured_gain = length
                    - path
                        .windows(2)
                        .map(|w| (w[1].x - w[0].x).hypot(w[1].z - w[0].z))
                        .sum::<f32>();
                if measured_gain > best_gain
                    && new_peak <= MAX_NEW_TURN
                    && old_peak - new_peak >= MIN_TURN_GAIN
                {
                    best_gain = measured_gain;
                    best = Some((first, last, path));
                }
            }
        }
        if let Some(patch) = best {
            patches.push(patch);
        }
    }
    Ok(patches)
}

fn bounded_opposing_bends(route: &[DetourPoint], turns: &[f32], limit: usize) -> Vec<usize> {
    bounded_strongest_bends(turns, limit, |bend, turn| {
        if turn.abs() < 42.0 {
            return false;
        }
        let index = bend - 1;
        turns
            .iter()
            .enumerate()
            .skip(index.saturating_sub(3))
            .take(index.min(3) + 4)
            .any(|(other, &next)| {
                let at = other + 1;
                other != index
                    && next.abs() >= 25.0
                    && next.signum() != turn.signum()
                    && route[bend.min(at)..=bend.max(at)]
                        .windows(2)
                        .map(|w| (w[1].x - w[0].x).hypot(w[1].z - w[0].z))
                        .sum::<f32>()
                        <= 2.0
            })
    })
}

fn bounded_strongest_bends(
    turns: &[f32],
    limit: usize,
    eligible: impl Fn(usize, f32) -> bool,
) -> Vec<usize> {
    let mut strongest = Vec::with_capacity(limit);
    for (index, &turn) in turns.iter().enumerate() {
        let bend = index + 1;
        if !eligible(bend, turn) {
            continue;
        }
        // Top-L bounded insertion retains stable ranking for equal turns.
        let slot = strongest.partition_point(|&other: &usize| turns[other - 1].abs() >= turn.abs());
        if slot < limit {
            if strongest.len() == limit {
                strongest.pop();
            }
            strongest.insert(slot, bend);
        }
    }
    strongest
}

fn signed_horizontal_turn(a: DetourPoint, b: DetourPoint, c: DetourPoint) -> f32 {
    let (ux, uz) = (b.x - a.x, b.z - a.z);
    let (vx, vz) = (c.x - b.x, c.z - b.z);
    if ux.hypot(uz) < 0.01 || vx.hypot(vz) < 0.01 {
        return 0.0;
    }
    (ux * vz - uz * vx).atan2(ux * vx + uz * vz).to_degrees()
}

#[cfg(test)]
#[test]
fn local_smoothing_keeps_an_isolated_corner_and_catches_a_short_zigzag() {
    let p = |x, z| DetourPoint { x, y: 0., z };
    let isolated = [p(0., 0.), p(1., 0.), p(1., 1.), p(1., 2.)];
    let zigzag = [p(0., 0.), p(1., 0.), p(1., 1.), p(2., 1.)];
    let detect = |route: &[DetourPoint], limit| {
        let turns = route
            .windows(3)
            .map(|w| signed_horizontal_turn(w[0], w[1], w[2]))
            .collect::<Vec<_>>();
        bounded_opposing_bends(route, &turns, limit)
    };
    assert!(detect(&isolated, 12).is_empty());
    assert_eq!(detect(&zigzag, 12), vec![1, 2]);
    assert_eq!(detect(&zigzag, 1), vec![1]);
}

/// A shortcut must cross actual portals, not merely land on another floor.
fn crosses_portal(start: DetourPoint, end: DetourPoint, portal: [DetourPoint; 2]) -> bool {
    let cross = |ax: f32, az: f32, bx: f32, bz: f32| ax * bz - az * bx;
    let dx = end.x - start.x;
    let dz = end.z - start.z;
    let px = portal[1].x - portal[0].x;
    let pz = portal[1].z - portal[0].z;
    let qx = portal[0].x - start.x;
    let qz = portal[0].z - start.z;
    let denominator = cross(dx, dz, px, pz);
    if denominator.abs() <= 1e-6 {
        // Collinear movement can start on a shared edge.
        let length = px * px + pz * pz;
        if length <= 1e-6 {
            return false;
        }
        let t = ((start.x - portal[0].x) * px + (start.z - portal[0].z) * pz) / length;
        return (0.0..=1.0).contains(&t) && cross(qx, qz, px, pz).abs() / length.sqrt() <= 0.001;
    }
    let t = cross(qx, qz, px, pz) / denominator;
    let u = cross(qx, qz, dx, dz) / denominator;
    (-0.0001..=1.0001).contains(&t) && (-0.0001..=1.0001).contains(&u)
}

/// Retain the ordered polygon corridor while checking the sampled polyline.
/// Uncertain smoothing falls back to explicit per-polygon portal traversal.
fn validate_corridor_order(
    tiles: &[DetourTile],
    graph: &HashMap<PolygonRef, Vec<GraphEdge>>,
    corridor: &[PolygonRef],
    route: &[DetourPoint],
) -> Result<()> {
    crate::timing::measure(
        |t| &mut t.collision_validation_us,
        || {
            let mut cursor = 0;
            let supports = |polygon: PolygonRef, point: DetourPoint| {
                tiles[polygon.tile]
                    .closest_point_on_polygon(polygon.polygon, point)
                    .is_some_and(|surface| {
                        (surface.x - point.x).hypot(surface.z - point.z) <= 0.001
                            && (surface.y - point.y).abs() <= 0.05
                    })
            };
            let first = *corridor.first().context("empty polygon corridor")?;
            let start = *route.first().context("empty surface route")?;
            if !supports(first, start) {
                bail!("route starts on a different corridor surface");
            }
            for segment in route.windows(2) {
                while !supports(corridor[cursor], segment[1]) {
                    let next = *corridor
                        .get(cursor + 1)
                        .context("route left its ordered corridor")?;
                    let edge = graph
                        .get(&corridor[cursor])
                        .into_iter()
                        .flatten()
                        .find(|edge| edge.to == next)
                        .context("missing ordered corridor portal")?;
                    if !crosses_portal(segment[0], segment[1], edge.portal) {
                        bail!("route changes polygon without crossing its portal");
                    }
                    cursor += 1;
                }
            }
            // A destination on a shared boundary can still belong to the last polygon.
            if cursor + 1 < corridor.len()
                && !supports(*corridor.last().unwrap(), *route.last().unwrap())
            {
                bail!("route did not reach its destination surface");
            }
            Ok(())
        },
    )
}

/// Append a sampled surface segment within `polygon`. If the direct line
/// hits an internal detail-mesh `RouteGradeViolation`, roll back any partial
/// samples and try a bounded two-segment lateral detour inside that same
/// polygon. Every detour sample passes the exact same `route_grade_supported`
/// check via `append_polygon_surface_segment`.
fn append_polygon_surface_segment_or_detour(
    tiles: &[DetourTile],
    polygon: PolygonRef,
    start: DetourPoint,
    end: DetourPoint,
    sample_spacing: f32,
    route: &mut Vec<DetourPoint>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<()> {
    let saved_len = route.len();
    match append_polygon_surface_segment(tiles, polygon, start, end, sample_spacing, route) {
        Ok(()) => Ok(()),
        Err(error) => {
            if error.downcast_ref::<RouteGradeViolation>().is_some()
                && let Some(detour) = try_lateral_polygon_detour(
                    tiles,
                    polygon,
                    start,
                    end,
                    sample_spacing,
                    cancelled,
                )?
            {
                route.truncate(saved_len);
                let skip = usize::from(route.last() == detour.first());
                route.extend_from_slice(&detour[skip..]);
                tracing::debug!(
                    ?polygon,
                    execution_points = detour.len(),
                    "routed around internal grade spike via lateral line inside polygon"
                );
                return Ok(());
            }
            route.truncate(saved_len);
            Err(error)
        }
    }
}

pub(super) fn append_polygon_surface_segment(
    tiles: &[DetourTile],
    polygon: PolygonRef,
    start: DetourPoint,
    end: DetourPoint,
    sample_spacing: f32,
    route: &mut Vec<DetourPoint>,
) -> Result<()> {
    let tile = tiles
        .get(polygon.tile)
        .context("navigation corridor tile is unavailable")?;
    append_sampled_surface_segment(start, end, sample_spacing, route, |point| {
        let y = tile
            .surface_height(polygon.polygon, point.x, point.z)
            .context("navigation corridor sample has no walkable surface")?;
        let agent = crate::vmap::GroundAgent::from_header(&tile.header)
            .context("navigation corridor agent grade is unavailable")?;
        Ok((DetourPoint { y, ..point }, agent, polygon))
    })
}

pub(super) fn surface_point_in_polygon(
    tiles: &[DetourTile],
    polygon: PolygonRef,
    point: DetourPoint,
) -> Result<DetourPoint> {
    let tile = tiles
        .get(polygon.tile)
        .context("navigation corridor tile is unavailable")?;
    let projected = tile
        .closest_point_on_polygon(polygon.polygon, point)
        .context("navigation corridor point has no polygon surface")?;
    Ok(projected)
}

/// Resolve an X/Z sample to the closest surface that belongs to the original
/// A* corridor. This is the safety check around funnel smoothing: the model and
/// executor never get to trust a straight chord unless each dense sample stays
/// on one of the corridor's walkable polygons.
pub(super) fn corridor_surface_at_point(
    tiles: &[DetourTile],
    corridor: &[PolygonRef],
    point: DetourPoint,
) -> Option<DetourPoint> {
    corridor_surface_with_grade(tiles, corridor, point).map(|(surface, _, _)| surface)
}

fn corridor_surface_with_grade(
    tiles: &[DetourTile],
    corridor: &[PolygonRef],
    point: DetourPoint,
) -> Option<(DetourPoint, crate::vmap::GroundAgent, PolygonRef)> {
    const HORIZONTAL_EPSILON: f32 = 0.08;
    corridor
        .iter()
        .copied()
        .filter_map(|polygon| {
            let tile = tiles.get(polygon.tile)?;
            let candidate = tile.closest_point_on_polygon(polygon.polygon, point)?;
            let horizontal = (candidate.x - point.x).hypot(candidate.z - point.z);
            if horizontal > HORIZONTAL_EPSILON {
                return None;
            }
            // Overlapping floors can share X/Z. Keep the surface closest to the
            // expected funnel height so a ground route cannot jump layers.
            let vertical = (candidate.y - point.y).abs();
            let agent = crate::vmap::GroundAgent::from_header(&tile.header)?;
            Some((horizontal, vertical, candidate, agent, polygon))
        })
        .min_by(|left, right| {
            left.0
                .total_cmp(&right.0)
                .then_with(|| left.1.total_cmp(&right.1))
        })
        .map(|(_, _, candidate, agent, polygon)| (candidate, agent, polygon))
}

pub(super) fn append_corridor_surface_segment(
    tiles: &[DetourTile],
    corridor: &[PolygonRef],
    start: DetourPoint,
    end: DetourPoint,
    sample_spacing: f32,
    route: &mut Vec<DetourPoint>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<()> {
    crate::timing::measure(
        |t| &mut t.collision_validation_us,
        || {
            append_sampled_surface_segment(start, end, sample_spacing, route, |point| {
                ensure_route_not_cancelled(cancelled)?;
                corridor_surface_with_grade(tiles, corridor, point)
                    .context("funnel shortcut leaves the walkable navigation corridor")
            })
        },
    )
}

fn append_sampled_surface_segment(
    start: DetourPoint,
    end: DetourPoint,
    sample_spacing: f32,
    route: &mut Vec<DetourPoint>,
    surface_at: impl Fn(DetourPoint) -> Result<(DetourPoint, crate::vmap::GroundAgent, PolygonRef)>,
) -> Result<()> {
    let distance = (end.x - start.x).hypot(end.z - start.z);
    let steps = (distance / sample_spacing.max(0.25)).ceil().max(1.0) as usize;
    let (mut previous, mut previous_agent, mut previous_polygon) = surface_at(start)?;
    let dense_per_step = (distance / steps as f32 / super::vision::CONNECTED_SURFACE_SAMPLE_YARDS)
        .ceil()
        .max(1.) as usize;
    for step in 1..=steps {
        for substep in 1..=dense_per_step {
            let ratio = ((step - 1) as f32 + substep as f32 / dense_per_step as f32) / steps as f32;
            let point = DetourPoint {
                x: start.x + (end.x - start.x) * ratio,
                y: start.y + (end.y - start.y) * ratio,
                z: start.z + (end.z - start.z) * ratio,
            };
            let (surface, agent, polygon) = surface_at(point)?;
            if !route_grade_supported(previous, surface, previous_agent, agent) {
                return Err(RouteGradeViolation {
                    from_polygon: previous_polygon,
                    to_polygon: polygon,
                    from: previous,
                    to: surface,
                }
                .into());
            }
            previous = surface;
            previous_agent = agent;
            previous_polygon = polygon;
            if substep == dense_per_step
                && route.last().is_none_or(|last| {
                    (last.x - surface.x).hypot(last.z - surface.z) > 0.01
                        || (last.y - surface.y).abs() > 0.01
                })
            {
                route.push(surface);
            }
        }
    }
    Ok(())
}

pub(super) fn log_nearest_polygon_failure(
    endpoint: &str,
    tiles: &[DetourTile],
    point: DetourPoint,
    allow_water: bool,
    tuning: &NavigationTuning,
) -> String {
    let wow = point.to_wow();
    let mut total_polygons = 0usize;
    let mut walkable_polygons = 0usize;
    let mut closest: Option<(f32, f32, f32, usize, usize, DetourPoint)> = None;
    for (tile_index, tile) in tiles.iter().enumerate() {
        total_polygons += tile.polygons.len();
        for (polygon_index, polygon) in tile.polygons.iter().enumerate() {
            if !polygon.walkable(allow_water) {
                continue;
            }
            walkable_polygons += 1;
            let Some(candidate) = tile.closest_point_on_polygon(polygon_index, point) else {
                continue;
            };
            let horizontal =
                ((candidate.x - point.x).powi(2) + (candidate.z - point.z).powi(2)).sqrt();
            let vertical = (candidate.y - point.y).abs();
            let distance = distance3(candidate, point);
            if closest.as_ref().is_none_or(|current| distance < current.0) {
                closest = Some((
                    distance,
                    horizontal,
                    vertical,
                    tile_index,
                    polygon_index,
                    candidate,
                ));
            }
        }
    }
    if let Some((distance, horizontal, vertical, tile_index, polygon_index, candidate)) = closest {
        let candidate_wow = candidate.to_wow();
        let tile = &tiles[tile_index];
        tracing::debug!(
            endpoint,
            wow_x = wow.0,
            wow_y = wow.1,
            wow_z = wow.2,
            detour_x = point.x,
            detour_y = point.y,
            detour_z = point.z,
            loaded_tiles = tiles.len(),
            total_polygons,
            walkable_polygons,
            closest_tile_index = tile_index,
            closest_tile_x = tile.header.x,
            closest_tile_y = tile.header.y,
            closest_tile_layer = tile.header.layer,
            closest_polygon = polygon_index,
            closest_distance = distance,
            horizontal_offset = horizontal,
            vertical_offset = vertical,
            closest_wow_x = candidate_wow.0,
            closest_wow_y = candidate_wow.1,
            closest_wow_z = candidate_wow.2,
            allowed_horizontal = tuning.nearest_horizontal_yards,
            allowed_vertical = tuning.nearest_vertical_yards,
            allow_water,
            "nearest walkable polygon diagnostic"
        );
        format!(
            "endpoint={endpoint} point=({:.3},{:.3},{:.3}) loaded_tiles={} total_polygons={} walkable_polygons={} closest_tile=({}, {}, layer {}) closest_polygon={} closest=({:.3},{:.3},{:.3}) horizontal_offset={:.3} vertical_offset={:.3} distance={:.3} allowed_horizontal={:.3} allowed_vertical={:.3} allow_water={}",
            wow.0,
            wow.1,
            wow.2,
            tiles.len(),
            total_polygons,
            walkable_polygons,
            tile.header.x,
            tile.header.y,
            tile.header.layer,
            polygon_index,
            candidate_wow.0,
            candidate_wow.1,
            candidate_wow.2,
            horizontal,
            vertical,
            distance,
            tuning.nearest_horizontal_yards,
            tuning.nearest_vertical_yards,
            allow_water
        )
    } else {
        tracing::debug!(
            endpoint,
            wow_x = wow.0,
            wow_y = wow.1,
            wow_z = wow.2,
            loaded_tiles = tiles.len(),
            total_polygons,
            walkable_polygons,
            allow_water,
            "nearest walkable polygon diagnostic found no walkable polygon candidates"
        );
        format!(
            "endpoint={endpoint} point=({:.3},{:.3},{:.3}) loaded_tiles={} total_polygons={} walkable_polygons={} no_walkable_candidate=true allow_water={}",
            wow.0,
            wow.1,
            wow.2,
            tiles.len(),
            total_polygons,
            walkable_polygons,
            allow_water
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Four-yard grid cells with explicit edge links. Identical XY cells on
    // different levels are intentionally disconnected; only an authored ramp
    // could join them. Detour uses y for vertical.
    fn ordinary_surface_grid(cells: &[(i32, i32, i32)], rise_per_x: f32) -> DetourTile {
        let mut vertices = Vec::new();
        let mut polygons = Vec::new();
        for &(x, z, floor) in cells {
            let first = vertices.len() as u16;
            let (x, z) = (4. * x as f32, 4. * z as f32);
            for (dx, dz) in [(0., 0.), (4., 0.), (4., 4.), (0., 4.)] {
                vertices.push([x + dx, floor as f32 + rise_per_x * (x + dx), z + dz]);
            }
            polygons.push([first, first + 1, first + 2, first + 3]);
        }
        let refs: Vec<&[u16]> = polygons.iter().map(|poly| poly.as_slice()).collect();
        let mut tile = test_tile(vertices, &refs);
        for (index, detail) in tile.detail_meshes.iter_mut().enumerate() {
            detail.triangle_base = (2 * index) as u32;
            detail.triangle_count = 2;
            tile.detail_triangles.extend([[0, 1, 2, 0], [0, 2, 3, 0]]);
        }
        for (polygon, &(x, z, floor)) in tile.polygons.iter_mut().zip(cells) {
            polygon.neighbors = [(0, -1), (1, 0), (0, 1), (-1, 0)]
                .into_iter()
                .map(|(dx, dz)| {
                    cells
                        .iter()
                        .position(|&cell| cell == (x + dx, z + dz, floor))
                        .map_or(0, |index| index as u16 + 1)
                })
                .collect();
        }
        tile
    }

    // Preserve the reference implementation's fail-closed transition checks.
    // Reuse the existing synthetic surface fixture; no live map is required.
    fn disconnected_transition_fixture() -> DetourTile {
        let mut tile = ordinary_surface_grid(&[(0, 0, 0), (5, 0, 0)], 0.);
        tile.off_mesh_connections.push(OffMeshConnection {
            start: DetourPoint {
                x: 3.,
                y: 0.,
                z: 2.,
            },
            end: DetourPoint {
                x: 21.,
                y: 0.,
                z: 2.,
            },
            radius: 0.5,
            polygon: 0,
            bidirectional: false,
            side: 0,
            user_id: 1,
        });
        tile
    }

    #[test]
    fn unconfirmed_server_transition_remains_disconnected() {
        let tile = disconnected_transition_fixture();
        let connection = &tile.off_mesh_connections[0];
        let start = connection.start;
        let end = DetourPoint {
            x: 23.,
            ..connection.end
        };
        let error = route_loaded_tiles(&[tile], start, end, false, 64)
            .expect_err("an unconfirmed transition is not a walkable ground connection");
        assert!(matches!(
            error.downcast_ref::<NavigationError>(),
            Some(NavigationError::Disconnected { .. })
        ));
    }

    #[test]
    fn invalid_transition_radius_remains_disconnected() {
        let mut tile = disconnected_transition_fixture();
        tile.off_mesh_connections[0].start.x = 6.;
        let start = DetourPoint {
            x: 1.,
            y: 0.,
            z: 2.,
        };
        let end = DetourPoint {
            x: 23.,
            y: 0.,
            z: 2.,
        };
        let error = route_loaded_tiles(&[tile], start, end, false, 64)
            .expect_err("a transition outside its authored radius must not be accepted");
        assert!(matches!(
            error.downcast_ref::<NavigationError>(),
            Some(NavigationError::Disconnected { .. })
        ));
    }

    #[test]
    fn gentle_corridor_beats_a_walkable_direct_ridge_in_both_directions() {
        let cells: Vec<_> = (0..9).flat_map(|x| [(x, 0, 0), (x, 1, 0)]).collect();
        let mut tile = ordinary_surface_grid(&cells, 0.);
        for [x, height, z] in &mut tile.vertices {
            if *z == 0. && (16.0..=20.0).contains(x) {
                *height = 3.6;
            }
        }
        let tiles = [tile];
        let graph = build_graph(&tiles, false, &|| false).unwrap();
        let a = DetourPoint {
            x: 1.,
            y: 0.,
            z: 0.5,
        };
        let b = DetourPoint { x: 35., ..a };
        for (start, end, first, last) in [(a, b, 0, 16), (b, a, 16, 0)] {
            let direct = connected_direct_surface_route(
                &tiles,
                graph.edges(),
                (
                    PolygonRef {
                        tile: 0,
                        polygon: first,
                    },
                    start,
                ),
                (
                    PolygonRef {
                        tile: 0,
                        polygon: last,
                    },
                    end,
                ),
                0.5,
                &|| false,
            )
            .unwrap()
            .expect("the direct ridge must also be walkable");
            // Exhausting the optional search must preserve the valid direct path.
            assert_eq!(
                route_loaded_tiles(&tiles, start, end, false, 1).unwrap(),
                direct
            );
            let selected = route_loaded_tiles(&tiles, start, end, false, 64).unwrap();
            assert_eq!(selected.first(), Some(&start));
            assert_eq!(selected.last(), Some(&end));
            assert!(
                selected.iter().any(|p| p.z >= 4.),
                "route stayed on the ridge"
            );
            assert!(selected.iter().all(|p| p.y < 1.));
            let length = |path: &[DetourPoint]| {
                path.windows(2)
                    .map(|pair| distance3(pair[0], pair[1]))
                    .sum::<f32>()
            };
            assert!(length(&selected) <= 1.25 * length(&direct));
        }
    }

    #[test]
    fn cancelled_funnel_sampling_cannot_fall_back_to_an_execution_route() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let tiles = [ordinary_surface_grid(
            &[(0, 0, 0), (1, 0, 0), (2, 0, 0)],
            0.,
        )];
        let graph = build_graph(&tiles, false, &|| false).unwrap();
        let corridor = [0, 1, 2].map(|polygon| PolygonRef { tile: 0, polygon });
        let start = DetourPoint {
            x: 1.,
            y: 0.,
            z: 2.,
        };
        let end = DetourPoint {
            x: 11.,
            y: 0.,
            z: 2.,
        };
        let calls = AtomicUsize::new(0);
        let result =
            corridor_surface_route(&tiles, graph.edges(), &corridor, start, end, 0.5, &|| {
                calls.fetch_add(1, Ordering::Relaxed) >= 4
            });
        assert!(matches!(
            result.unwrap_err().downcast_ref::<NavigationError>(),
            Some(NavigationError::Cancelled)
        ));
        let clear =
            corridor_surface_route(&tiles, graph.edges(), &corridor, start, end, 0.5, &|| false)
                .unwrap();
        assert_eq!(clear.last(), Some(&end));
    }

    #[test]
    fn ordinary_flat_and_slope_routes_stay_on_the_connected_surface() {
        for rise in [0., 0.125] {
            let tiles = [ordinary_surface_grid(
                &[(0, 0, 0), (1, 0, 0), (2, 0, 0)],
                rise,
            )];
            let start = DetourPoint {
                x: 1.,
                y: rise,
                z: 2.,
            };
            let end = DetourPoint {
                x: 11.,
                y: 11. * rise,
                z: 2.,
            };
            let route = route_loaded_tiles(&tiles, start, end, false, 64).unwrap();
            assert_eq!(route.first(), Some(&start));
            assert_eq!(route.last(), Some(&end));
            assert!(route.windows(2).all(|points| points[0].x <= points[1].x));
            assert!(
                route
                    .iter()
                    .all(|point| (point.y - rise * point.x).abs() < 0.001)
            );
        }
    }

    #[test]
    fn indexed_local_step_support_matches_full_predicate_and_rejects_remote_floor() {
        let tile = super::super::surface::IndexedTile::new(ordinary_surface_grid(
            &[(0, 0, 0), (0, 0, 8), (2, 0, 0)],
            0.,
        ));
        for (point, expected) in [
            (
                DetourPoint {
                    x: 2.,
                    y: 0.,
                    z: 2.,
                },
                Some(0),
            ),
            (
                DetourPoint {
                    x: 2.,
                    y: 8.,
                    z: 2.,
                },
                Some(1),
            ),
            (
                DetourPoint {
                    x: 2.,
                    y: 4.,
                    z: 2.,
                },
                None,
            ),
            (
                DetourPoint {
                    x: 6.,
                    y: 0.,
                    z: 2.,
                },
                None,
            ),
            (
                DetourPoint {
                    x: 10.,
                    y: 0.,
                    z: 2.,
                },
                Some(2),
            ),
        ] {
            let (x, y, z) = point.to_wow();
            let vertical = crate::vmap::FLOOR_MATCH_YARDS;
            let indexed =
                tile.nearest_polygon_in(point, 0.05, vertical, false, tile.nearby([x, y, z]));
            assert_eq!(indexed, tile.nearest_polygon(point, 0.05, vertical, false));
            assert_eq!(indexed.map(|candidate| candidate.polygon), expected);
        }
    }

    #[test]
    fn ordinary_switchback_uses_the_connected_end_instead_of_cutting_the_gap() {
        let tiles = [ordinary_surface_grid(
            &[
                (0, 0, 0),
                (1, 0, 0),
                (2, 0, 0),
                (2, 1, 0),
                (2, 2, 0),
                (1, 2, 0),
                (0, 2, 0),
            ],
            0.,
        )];
        let start = DetourPoint {
            x: 1.,
            y: 0.,
            z: 2.,
        };
        let end = DetourPoint {
            x: 1.,
            y: 0.,
            z: 10.,
        };
        let route = route_loaded_tiles(&tiles, start, end, false, 64).unwrap();
        assert_eq!(route.last(), Some(&end));
        assert!(
            route.iter().any(|point| point.x >= 8.),
            "the passage connects only at the far end"
        );
        // Sample each straight segment inside the central gap, where no
        // walkable cell exists until the rightmost column.
        for pair in route.windows(2) {
            for i in 0..=64 {
                let t = i as f32 / 64.;
                let x = pair[0].x + (pair[1].x - pair[0].x) * t;
                let z = pair[0].z + (pair[1].z - pair[0].z) * t;
                assert!(z <= 4.001 || z >= 7.999 || x >= 7.999);
            }
        }
    }

    #[test]
    fn ordinary_stacked_tunnel_ground_and_bridge_do_not_share_routes() {
        let cells: Vec<_> = [0, 4, 8]
            .into_iter()
            .flat_map(|floor| [(0, 0, floor), (1, 0, floor), (2, 0, floor)])
            .collect();
        let tiles = [ordinary_surface_grid(&cells, 0.)];
        for (floor, alternate) in [(0., 4.), (4., 8.), (8., 0.)] {
            let start = DetourPoint {
                x: 1.,
                y: floor,
                z: 2.,
            };
            let end = DetourPoint {
                x: 11.,
                y: floor,
                z: 2.,
            };
            let route = route_loaded_tiles(&tiles, start, end, false, 64).unwrap();
            assert_eq!(route.last(), Some(&end));
            assert!(route.iter().all(|point| (point.y - floor).abs() < 0.001));
            assert!(
                route_loaded_tiles(
                    &tiles,
                    start,
                    DetourPoint {
                        y: alternate,
                        ..end
                    },
                    false,
                    64
                )
                .is_err()
            );
        }
    }

    #[test]
    fn direct_route_cannot_replace_its_last_point_with_an_unreached_stacked_floor() {
        let tile = test_tile(
            vec![
                [0., 0., 0.],
                [3., 0., 0.],
                [3., 0., 3.],
                [0., 0., 3.],
                [0., 1., 0.],
                [3., 1., 0.],
                [3., 1., 3.],
                [0., 1., 3.],
            ],
            &[&[0, 1, 2, 3], &[4, 5, 6, 7]],
        );
        let from_poly = PolygonRef {
            tile: 0,
            polygon: 0,
        };
        let to_poly = PolygonRef {
            tile: 0,
            polygon: 1,
        };
        let from = DetourPoint {
            x: 0.5,
            y: 0.0,
            z: 0.5,
        };
        let to = DetourPoint {
            x: 2.5,
            y: 1.0,
            z: 0.5,
        };
        let tiles = [tile];
        assert!(
            connected_direct_surface_route(
                &tiles,
                &HashMap::new(),
                (from_poly, from),
                (to_poly, to),
                1.0,
                &|| false
            )
            .unwrap()
            .is_none()
        );
        let same_floor = DetourPoint { y: 0.0, ..to };
        assert!(
            connected_direct_surface_route(
                &tiles,
                &HashMap::new(),
                (from_poly, from),
                (from_poly, same_floor),
                1.0,
                &|| false
            )
            .unwrap()
            .is_some()
        );
    }

    #[test]
    fn anvilmar_doorway_exit_and_entry_routes_succeed_with_deployed_assets() {
        let dir = std::path::Path::new("/Volumes/SSD/WoWDev/azeroth-server/data/mmaps");
        if !dir.exists() {
            return;
        }
        let cache = super::super::NavigationData::new(dir).unwrap();
        let inside = (-6063.0444, 387.1657, 392.7627);
        let outside = (-6222.47, 688.973, 383.2498);
        let exit = cache
            .route(0, inside, outside, false)
            .expect("Anvilmar exit route should find a valid corridor");
        assert!(exit.len() >= 2);
        let entry = cache
            .route(0, outside, inside, false)
            .expect("Anvilmar entry route should find a valid corridor");
        assert!(entry.len() >= 2);
    }

    #[test]
    fn route_grade_supported_still_rejects_steep_same_polygon_detail_step() {
        let from = DetourPoint::from_wow(-6081.026, 396.05124, 393.8244).unwrap();
        let to = DetourPoint::from_wow(-6081.0464, 396.29227, 394.41238).unwrap();
        let agent = crate::vmap::GroundAgent {
            radius: 0.6,
            height: 2.0,
            slope_degrees: 60.0,
            climb: 1.6,
        };
        assert!(!route_grade_supported(from, to, agent, agent));
    }
}
