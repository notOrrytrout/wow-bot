//! Navigation cache responsibilities.

#[allow(unused_imports)]
use super::format::*;
#[allow(unused_imports)]
use super::graph::*;
#[allow(unused_imports)]
use super::route::*;
#[allow(unused_imports)]
use super::*;
use crate::asset::{MetadataIdentity as AssetIdentity, metadata_identity as asset_identity};

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// Clip the segment in Detour's XZ plane against a convex polygon of
/// either winding. Double precision keeps edge contacts at the same t.
fn footprint_interval(chord: [DetourPoint; 2], poly: &[DetourPoint]) -> Option<(f64, f64)> {
    let edges = || poly.iter().zip(poly.iter().cycle().skip(1));
    let area = edges()
        .map(|(a, b)| f64::from(a.x) * f64::from(b.z) - f64::from(b.x) * f64::from(a.z))
        .sum::<f64>();
    if area == 0. || !area.is_finite() {
        return None;
    }
    let (mut lo, mut hi) = (0_f64, 1_f64);
    for (a, b) in edges() {
        let dist = |p: DetourPoint| {
            area.signum()
                * ((f64::from(b.x) - f64::from(a.x)) * (f64::from(p.z) - f64::from(a.z))
                    - (f64::from(b.z) - f64::from(a.z)) * (f64::from(p.x) - f64::from(a.x)))
        };
        let [d, e] = chord.map(dist);
        if d < 0. && e < 0. {
            return None;
        }
        if d < 0. {
            lo = lo.max(d / (d - e));
        } else if e < 0. {
            hi = hi.min(d / (d - e));
        }
    }
    (lo <= hi).then_some((lo, hi))
}

#[derive(Debug)]
pub(super) struct CachedTile {
    raw: MmapTile,
    parsed: OnceLock<std::result::Result<Arc<super::surface::IndexedTile>, String>>,
    identity: AssetIdentity,
}

impl CachedTile {
    fn parsed(&self) -> Result<Arc<super::surface::IndexedTile>> {
        self.parsed
            .get_or_init(|| {
                self.raw
                    .detour_tile()
                    .map(super::surface::IndexedTile::new)
                    .map(Arc::new)
                    .map_err(|error| format!("{error:#}"))
            })
            .clone()
            .map_err(anyhow::Error::msg)
    }
}

#[derive(Debug)]
pub(super) struct TileCache {
    pub(super) entries: HashMap<PathBuf, Arc<CachedTile>>,
    pub(super) order: VecDeque<PathBuf>,
    pub(super) capacity: usize,
}

impl TileCache {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    fn insert(&mut self, path: PathBuf, tile: Arc<CachedTile>) {
        self.order.retain(|known| known != &path);
        self.order.push_back(path.clone());
        self.entries.insert(path, tile);
        while self.entries.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }
}

/// One query owns one checked view of each requested tile. Load lazily so
/// cancellation and route-projection budgets apply before the next tile is read.
struct GeometryBatch<'a> {
    navigation: &'a NavigationData,
    map_id: u32,
    tiles: HashMap<(i32, i32), Option<GeometryTile>>,
}

struct GeometryTile {
    path: PathBuf,
    geometry: Arc<super::surface::IndexedTile>,
    identity: AssetIdentity,
}

impl GeometryTile {
    fn matches_surface(&self, map: u32, s: super::surface::RouteSurface) -> bool {
        let h = &self.geometry.header;
        s.identity.map_id == map
            && self.identity == s.asset_identity
            && s.identity.tile == [h.x, h.y, h.layer]
            && s.kind == SurfaceKind::Ground
            && self
                .geometry
                .polygons
                .get(s.identity.polygon)
                .is_some_and(|p| {
                    p.walkable(false)
                        && SurfaceKind::from_flags(p.flags) == SurfaceKind::Ground
                        && p.flags == s.flags
                        && p.area == s.area
                })
    }
}

impl<'a> GeometryBatch<'a> {
    fn new(navigation: &'a NavigationData, map_id: u32) -> Self {
        Self {
            navigation,
            map_id,
            tiles: HashMap::new(),
        }
    }

    fn tile_at(&mut self, point: [f32; 3]) -> Option<&GeometryTile> {
        let grid = wow_grid(point[0], point[1]).ok()?;
        self.tiles
            .entry(grid)
            .or_insert_with(|| {
                let (x, y) = grid;
                let path = self
                    .navigation
                    .mmaps_dir
                    .join(format!("{:03}{x:02}{y:02}.mmtile", self.map_id));
                let tile = self.navigation.load_cached_tile(&path).ok()?;
                let geometry = tile.parsed().ok()?;
                if asset_identity(&path) != Some(tile.identity) {
                    return None;
                }
                Some(GeometryTile {
                    path,
                    geometry,
                    identity: tile.identity,
                })
            })
            .as_ref()
    }

    // Check each used asset again before returning evidence. A query observes
    // a stable tile set or returns unknown, never a mixture of revisions.
    fn is_current(&self) -> bool {
        self.tiles
            .values()
            .flatten()
            .all(|tile| asset_identity(&tile.path) == Some(tile.identity))
    }
}

const NEGATIVE_ROUTE_CACHE_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
struct CachedGraph {
    key: GraphKey,
    id: u64,
    graph: std::sync::Arc<RouteGraph>,
    complete_window: bool,
    params_identity: Option<AssetIdentity>,
}

/// Map-aware advisory topology. No state authorizes movement.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalConnection {
    Connected,
    Unknown,
    ProvenDisconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct GoalOpeningTopology {
    pub point: wow_domain::Vec3,
    pub connection: GoalConnection,
    /// Grade-weighted remaining cost along settled directed portal edges;
    /// not Euclidean distance, travelled distance or an executable route.
    pub connected_route_cost: Option<f32>,
    pub reason: &'static str,
}

impl GoalOpeningTopology {
    /// Stable ties preserve the directionally ranked survey order. Only a
    /// graph-connected cost can reorder two proven paths.
    pub(crate) fn rank(candidates: &mut [Self]) {
        let class = |connection| match connection {
            GoalConnection::Connected => 0_u8,
            GoalConnection::Unknown => 1,
            GoalConnection::ProvenDisconnected => 2,
        };
        candidates.sort_by(|left, right| {
            class(left.connection)
                .cmp(&class(right.connection))
                .then_with(|| {
                    left.connected_route_cost
                        .unwrap_or(f32::INFINITY)
                        .total_cmp(&right.connected_route_cost.unwrap_or(f32::INFINITY))
                })
        });
    }

    fn unknown(point: wow_domain::Vec3, reason: &'static str) -> Self {
        Self {
            point,
            connection: GoalConnection::Unknown,
            connected_route_cost: None,
            reason,
        }
    }
}

#[cfg(test)]
#[test]
fn connected_cost_ranks_detours_without_reordering_equal_or_unknown_evidence() {
    let opening = |x, z, connection, connected_route_cost| GoalOpeningTopology {
        point: wow_domain::Vec3::new(x, 0., z),
        connection,
        connected_route_cost,
        reason: "fixture",
    };
    let near_but_expensive = opening(1., 0., GoalConnection::Connected, Some(30.));
    let away_on_connected_stairs = opening(-10., 2., GoalConnection::Connected, Some(6.));
    let tied = opening(10., 3., GoalConnection::Connected, Some(6.));
    let unknown_a = opening(-1., 4., GoalConnection::Unknown, None);
    let unknown_b = opening(0., 4., GoalConnection::Unknown, None);
    let disconnected = opening(0., 10., GoalConnection::ProvenDisconnected, None);
    let mut candidates = [
        unknown_a,
        near_but_expensive,
        disconnected,
        away_on_connected_stairs,
        tied,
        unknown_b,
    ];
    GoalOpeningTopology::rank(&mut candidates);
    assert_eq!(
        candidates,
        [
            away_on_connected_stairs,
            tied,
            near_but_expensive,
            unknown_a,
            unknown_b,
            disconnected
        ]
    );
}

/// A hard negative is only possible for a closed loaded weak component
/// whose conservative geometry cannot touch the semantic arrival envelope.
fn closed_goal_component(
    graph: &RouteGraph,
    tiles: &[&DetourTile],
    start: PolygonRef,
    goal: (Option<DetourPoint>, f32),
    complete_window: bool,
    ground: &dyn Fn(PolygonRef) -> bool,
    stopped: &dyn Fn() -> bool,
) -> Result<(), &'static str> {
    if !complete_window {
        return Err("incomplete_tile_window");
    }
    if tiles
        .iter()
        .any(|tile| !tile.off_mesh_connections.is_empty())
    {
        return Err("off_mesh_transition_possible");
    }
    let (goal_detour, acceptable_range) = goal;
    let goal_detour = goal_detour.ok_or("invalid_goal")?;
    let mut visited = HashSet::from([start]);
    let mut pending = VecDeque::from([start]);
    while let Some(node) = pending.pop_front() {
        if stopped() || visited.len() >= GOAL_REACHABILITY_NODE_LIMIT {
            return Err("topology_budget");
        }
        let tile = &tiles[node.tile];
        let polygon = tile
            .polygons
            .get(node.polygon)
            .ok_or("unsupported_polygon")?;
        if !ground(node)
            || polygon
                .neighbors
                .iter()
                .any(|&neighbor| neighbor & EXTERNAL_LINK != 0)
        {
            return Err("open_or_unsupported_component");
        }
        // Any adjacent non-ground surface can invalidate an exhaustive
        // ground-only disconnection claim.
        if polygon.neighbors.iter().any(|&neighbor| {
            neighbor != 0
                && !ground(PolygonRef {
                    tile: node.tile,
                    polygon: usize::from(neighbor) - 1,
                })
        }) {
            return Err("unsupported_adjacent_surface");
        }
        // Conservative horizontal bounds: if any polygon might reach
        // the semantic arrival region, no negative claim even when
        // the exact target floor is a different component.
        let mut min = [f32::INFINITY; 2];
        let mut max = [f32::NEG_INFINITY; 2];
        for &vertex in &polygon.vertices {
            let v = tile
                .vertices
                .get(usize::from(vertex))
                .ok_or("unsupported_polygon")?;
            min[0] = min[0].min(v[0]);
            min[1] = min[1].min(v[2]);
            max[0] = max[0].max(v[0]);
            max[1] = max[1].max(v[2]);
        }
        if !min[0].is_finite()
            || goal_detour.x >= min[0] - acceptable_range - 1.
                && goal_detour.x <= max[0] + acceptable_range + 1.
                && goal_detour.z >= min[1] - acceptable_range - 1.
                && goal_detour.z <= max[1] + acceptable_range + 1.
        {
            return Err("possible_arrival_range_overlap");
        }
        for next in graph.weak_neighbors(node) {
            if visited.insert(next) {
                pending.push_back(next);
            }
        }
    }
    Ok(())
}

struct LoadedTiles {
    tiles: Vec<DetourTile>,
    names: Vec<String>,
    identities: Vec<(String, u64, std::time::SystemTime)>,
    cache_hits: usize,
    cache_misses: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NegativeRouteKey {
    graph_id: u64,
    start: [u32; 3],
    end: [u32; 3],
}

impl NegativeRouteKey {
    fn new(graph_id: u64, start: DetourPoint, end: DetourPoint) -> Self {
        // Neighboring endpoints can lie on opposite sides of a walkable
        // projection boundary or differ in recovery eligibility even when
        // the nearest polygon ID matches. Reuse only the exact failed query.
        let bits = |point: DetourPoint| {
            [point.x, point.y, point.z].map(|axis| if axis == 0.0 { 0 } else { axis.to_bits() })
        };
        Self {
            graph_id,
            start: bits(start),
            end: bits(end),
        }
    }
}

#[derive(Clone, Debug)]
struct NegativeRouteFailure {
    key: NegativeRouteKey,
    error: NavigationError,
}

#[derive(Debug)]
pub struct NavigationData {
    pub(super) mmaps_dir: PathBuf,
    pub(super) cache: Mutex<TileCache>,
    pub(super) tuning: NavigationTuning,
    graphs: Mutex<VecDeque<CachedGraph>>,
    next_graph_id: AtomicU64,
    negative_routes: Mutex<VecDeque<NegativeRouteFailure>>,
}

// Ordered file identity matters: PolygonRef contains a tile vector index.
type GraphKey = (u32, bool, Vec<(String, u64, std::time::SystemTime)>);

fn negative_route_cacheable(error: &NavigationError) -> bool {
    matches!(
        error,
        NavigationError::Disconnected { .. }
            | NavigationError::NoNearbyPolygon { .. }
            | NavigationError::NoRoute { .. }
    )
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct LocalSurfaceSample {
    pub available: bool,
    pub height: Option<f32>,
    pub tile: Option<[i32; 3]>,
    pub polygon: Option<usize>,
}

impl LocalSurfaceSample {
    fn unavailable() -> Self {
        Self {
            available: false,
            height: None,
            tile: None,
            polygon: None,
        }
    }
}

fn portal_side_on_own_ground(
    tile: &DetourTile,
    polygon_index: usize,
    map: u32,
    midpoint: DetourPoint,
) -> Option<(wow_domain::WorldPosition, SurfaceIdentity)> {
    let polygon = tile.polygons.get(polygon_index)?;
    if !polygon.walkable(false) || SurfaceKind::from_flags(polygon.flags) != SurfaceKind::Ground {
        return None;
    }
    let center = tile.polygon_center(polygon_index).ok()?;
    let (dx, dz) = (center.x - midpoint.x, center.z - midpoint.z);
    let length = dx.hypot(dz);
    if length < 0.1 {
        return None;
    }
    let fraction = (0.8 / length).min(0.8);
    let projected = tile.closest_point_on_polygon(
        polygon_index,
        DetourPoint {
            x: midpoint.x + dx * fraction,
            y: midpoint.y + (center.y - midpoint.y) * fraction,
            z: midpoint.z + dz * fraction,
        },
    )?;
    let (x, y, z) = projected.to_wow();
    Some((
        wow_domain::WorldPosition {
            map,
            point: wow_domain::Vec3::new(x, y, z),
            orientation: 0.,
        },
        SurfaceIdentity {
            map_id: map,
            tile: [tile.header.x, tile.header.y, tile.header.layer],
            polygon: polygon_index,
        },
    ))
}

#[derive(Clone, Debug)]
pub(crate) struct CachedCorridorPortal {
    pub boundary: [wow_domain::Vec3; 2],
    pub sides: [wow_domain::WorldPosition; 2],
    pub surfaces: [SurfaceIdentity; 2],
    pub assets: Vec<(PathBuf, AssetIdentity)>,
}

impl NavigationData {
    /// Read only the exact ordered edges from an already resident route graph.
    /// No new graph, file load, nearest polygon or geometric connection guess.
    pub(crate) fn cached_corridor_portals(
        &self,
        map: u32,
        pairs: &[[super::surface::RouteSurface; 2]],
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Vec<(usize, CachedCorridorPortal)> {
        self.cached_corridor_portals_at_fraction(map, pairs, 0.5, stopped)
    }

    /// Same resident reciprocal portal proof at an interior boundary sample.
    /// The result is advisory own-ground contact, not movement permission.
    pub(crate) fn cached_corridor_portals_at_fraction(
        &self,
        map: u32,
        pairs: &[[super::surface::RouteSurface; 2]],
        fraction: f32,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Vec<(usize, CachedCorridorPortal)> {
        if !fraction.is_finite() || !(0.0..1.0).contains(&fraction) {
            return Vec::new();
        }
        let Ok(graphs) = self.graphs.try_lock() else {
            return Vec::new();
        };
        let entries: Vec<_> = graphs
            .iter()
            .rev()
            .filter(|entry| entry.key.0 == map && !entry.key.1)
            .cloned()
            .collect();
        drop(graphs);
        let params_path = self.mmaps_dir.join(format!("{map:03}.mmap"));
        let mut result = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for entry in entries {
            if stopped() {
                break;
            }
            let Some(params_identity) = entry
                .params_identity
                .filter(|identity| asset_identity(&params_path) == Some(*identity))
            else {
                continue;
            };
            let Ok(cache) = self.cache.try_lock() else {
                break;
            };
            let cached: Option<Vec<_>> = entry
                .key
                .2
                .iter()
                .map(|(name, len, mtime)| {
                    let path = self.mmaps_dir.join(name);
                    cache
                        .entries
                        .get(&path)
                        .filter(|tile| tile.identity == (*len, *mtime))
                        .map(|tile| (path, tile.clone()))
                })
                .collect();
            drop(cache);
            let Some(cached) = cached else {
                continue;
            };
            let Some(tiles) = cached
                .iter()
                .map(|(_, tile)| tile.parsed().ok())
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            for (index, pair) in pairs.iter().enumerate() {
                if stopped() {
                    return result;
                }
                if seen.contains(&index) {
                    continue;
                }
                let lookup = |surface: super::surface::RouteSurface| {
                    let tile_index = tiles.iter().position(|tile| {
                        [tile.header.x, tile.header.y, tile.header.layer] == surface.identity.tile
                    })?;
                    let (path, cached) = &cached[tile_index];
                    (cached.identity == surface.asset_identity
                        && asset_identity(path) == Some(cached.identity))
                    .then_some(PolygonRef {
                        tile: tile_index,
                        polygon: surface.identity.polygon,
                    })
                };
                let Some((from, to)) = lookup(pair[0]).zip(lookup(pair[1])) else {
                    continue;
                };
                let Some(edge) = entry
                    .graph
                    .edges()
                    .get(&from)
                    .and_then(|edges| edges.iter().find(|edge| edge.to == to))
                else {
                    continue;
                };
                if !entry.graph.edges().get(&to).is_some_and(|edges| {
                    edges
                        .iter()
                        .any(|back| back.to == from && same_portal(back.portal, edge.portal))
                }) {
                    continue;
                }
                let boundary = if (from.tile, from.polygon) <= (to.tile, to.polygon) {
                    edge.portal
                } else {
                    entry
                        .graph
                        .edges()
                        .get(&to)
                        .and_then(|edges| {
                            edges.iter().find(|back| {
                                back.to == from && same_portal(back.portal, edge.portal)
                            })
                        })
                        .map_or(edge.portal, |back| back.portal)
                };
                let [a, b] = boundary;
                if (a.x - b.x).hypot(a.z - b.z) < 0.1 {
                    continue;
                }
                let interpolate = |a: f32, b: f32| {
                    if fraction == 0.5 {
                        (a + b) * 0.5
                    } else {
                        a + (b - a) * fraction
                    }
                };
                let midpoint = DetourPoint {
                    x: interpolate(a.x, b.x),
                    y: interpolate(a.y, b.y),
                    z: interpolate(a.z, b.z),
                };
                let Some((upper, lower)) =
                    portal_side_on_own_ground(&tiles[from.tile], from.polygon, map, midpoint).zip(
                        portal_side_on_own_ground(&tiles[to.tile], to.polygon, map, midpoint),
                    )
                else {
                    continue;
                };
                if upper.1 != pair[0].identity
                    || lower.1 != pair[1].identity
                    || upper.0.point.distance(lower.0.point) < 0.1
                {
                    continue;
                }
                let world = |p: DetourPoint| {
                    let (x, y, z) = p.to_wow();
                    wow_domain::Vec3::new(x, y, z)
                };
                let mut assets = vec![
                    (params_path.clone(), params_identity),
                    (cached[from.tile].0.clone(), cached[from.tile].1.identity),
                ];
                if from.tile != to.tile {
                    assets.push((cached[to.tile].0.clone(), cached[to.tile].1.identity));
                }
                seen.insert(index);
                result.push((
                    index,
                    CachedCorridorPortal {
                        boundary: [world(a), world(b)],
                        sides: [upper.0, lower.0],
                        surfaces: [upper.1, lower.1],
                        assets,
                    },
                ));
            }
            if seen.len() == pairs.len() {
                break;
            }
        }
        result.sort_by_key(|(index, _)| *index);
        result
    }
}

// Pilot-only geometry witnesses. These are graph edges, never doorway
// identities or movement authority. Production consumption requires separate
// verified connector and asset/catalog policy.
#[cfg(test)]
#[derive(Clone, Debug)]
pub(crate) struct LocalGroundPortal {
    pub boundary: [wow_domain::Vec3; 2],
    pub sides: [wow_domain::WorldPosition; 2],
    pub surfaces: [SurfaceIdentity; 2],
}
#[cfg(test)]
pub(crate) struct LocalPortalSurvey {
    pub portals: Vec<LocalGroundPortal>,
    pub tile_names: Vec<String>,
    pub complete: bool,
    identities: Vec<(PathBuf, AssetIdentity)>,
}
#[cfg(test)]
impl LocalPortalSurvey {
    pub fn assets_current(&self) -> bool {
        self.identities
            .iter()
            .all(|(path, identity)| asset_identity(path) == Some(*identity))
    }
}

#[cfg(test)]
impl NavigationData {
    /// Enumerate reciprocal ground graph edges inside a bounded pilot window.
    /// Each sample is projected onto its *own adjacent polygon*, not a global
    /// nearest floor. Completeness covers the clipped loaded graph only.
    pub(crate) fn local_ground_portals(
        &self,
        center: wow_domain::WorldPosition,
        radius: f32,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<LocalPortalSurvey> {
        use wow_domain::Vec3;
        if !radius.is_finite() || !(0.1..=80.).contains(&radius) {
            bail!("pilot entrance region radius is invalid");
        }
        let point = center.point;
        let first = wow_grid(point.x - radius, point.y - radius)?;
        let last = wow_grid(point.x + radius, point.y + radius)?;
        let (min_x, max_x) = (first.0.min(last.0), first.0.max(last.0));
        let (min_y, max_y) = (first.1.min(last.1), first.1.max(last.1));
        let expected = (max_x - min_x + 1) * (max_y - min_y + 1);
        if expected > 4 {
            bail!("pilot entrance region crosses too many tiles");
        }
        let params_path = self.mmaps_dir.join(format!("{:03}.mmap", center.map));
        let params_identity = asset_identity(&params_path).context("missing pilot map identity")?;
        let params = self.map_params(center.map)?;
        let LoadedTiles {
            tiles,
            names,
            identities,
            ..
        } = self.load_tile_window(center.map, min_x..=max_x, min_y..=max_y, &params, cancelled)?;
        if tiles.is_empty() {
            bail!("pilot entrance region has no movement-map data");
        }
        let mut complete = tiles.len() == expected as usize;
        let graph = build_graph(&tiles, false, cancelled)?;
        let mut polygons = graph.edges().keys().copied().collect::<Vec<_>>();
        polygons.sort_by_key(|polygon| (polygon.tile, polygon.polygon));
        let mut portals = Vec::new();
        let center_detour = DetourPoint::from_wow(point.x, point.y, point.z)?;
        'survey: for from in polygons {
            if cancelled() {
                complete = false;
                break;
            }
            let mut edges = graph.edges()[&from].clone();
            edges.sort_by_key(|edge| (edge.to.tile, edge.to.polygon));
            for edge in edges {
                if (from.tile, from.polygon) >= (edge.to.tile, edge.to.polygon) {
                    continue;
                }
                let a = edge.portal[0];
                let b = edge.portal[1];
                let midpoint = DetourPoint {
                    x: (a.x + b.x) * 0.5,
                    y: (a.y + b.y) * 0.5,
                    z: (a.z + b.z) * 0.5,
                };
                if (midpoint.x - center_detour.x).abs() > radius
                    || (midpoint.z - center_detour.z).abs() > radius
                    || (a.x - b.x).hypot(a.z - b.z) < 0.1
                {
                    continue;
                }
                if !graph.edges().get(&edge.to).is_some_and(|back| {
                    back.iter().any(|candidate| {
                        candidate.to == from && same_portal(candidate.portal, edge.portal)
                    })
                }) {
                    continue;
                }
                let side = |poly: PolygonRef| {
                    let projected = portal_side_on_own_ground(
                        tiles.get(poly.tile)?,
                        poly.polygon,
                        center.map,
                        midpoint,
                    )?;
                    ((projected.0.point.x - point.x).abs() <= radius
                        && (projected.0.point.y - point.y).abs() <= radius)
                        .then_some(projected)
                };
                let Some((first, second)) = side(from).zip(side(edge.to)) else {
                    continue;
                };
                if first.0.point.distance(second.0.point) < 0.1 {
                    continue;
                }
                let world = |p: DetourPoint| {
                    let (x, y, z) = p.to_wow();
                    Vec3::new(x, y, z)
                };
                portals.push(LocalGroundPortal {
                    boundary: [world(a), world(b)],
                    sides: [first.0, second.0],
                    surfaces: [first.1, second.1],
                });
                if portals.len() >= 4096 {
                    complete = false;
                    break 'survey;
                }
            }
        }
        portals.sort_by(|a, b| {
            let distance = |p: &LocalGroundPortal| {
                let a = p.boundary[0];
                let b = p.boundary[1];
                Vec3::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5, (a.z + b.z) * 0.5)
                    .distance(center.point)
            };
            distance(a)
                .total_cmp(&distance(b))
                .then_with(|| a.surfaces.cmp(&b.surfaces))
        });
        let mut identities = identities
            .into_iter()
            .map(|(name, len, modified)| (self.mmaps_dir.join(name), (len, modified)))
            .collect::<Vec<_>>();
        identities.push((params_path, params_identity));
        let survey = LocalPortalSurvey {
            portals,
            tile_names: names,
            complete,
            identities,
        };
        if !survey.assets_current() {
            bail!("pilot movement-map assets changed during enumeration");
        }
        Ok(survey)
    }
}

impl NavigationData {
    pub(crate) fn mmaps_dir(&self) -> &Path {
        &self.mmaps_dir
    }

    /// Agent shape and grade must come from the same checked MMAP assets
    /// that supply the ground probes. At a seam use the conservative limits
    /// across every sampled tile.
    pub(crate) fn ground_agent(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
    ) -> Option<crate::vmap::GroundAgent> {
        let mut batch = GeometryBatch::new(self, map_id);
        let mut agent = None::<crate::vmap::GroundAgent>;
        for point in points {
            let tile = batch.tile_at(*point)?;
            let next = crate::vmap::GroundAgent::from_header(&tile.geometry.header)?;
            agent = Some(agent.map_or(next, |old| old.merge(next)));
        }
        agent.filter(|value| batch.is_current() && value.valid())
    }

    /// Sample a short, bounded segment from route-local navmesh geometry.
    /// The caller must assess freshness immediately before using the result.
    pub fn local_geometry_sample(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
    ) -> Option<super::vision::LocalGeometrySample> {
        self.local_geometry_sample_capture(map_id, points, None)
    }

    // Capture the same actual queried tiles as the strict sample, without
    // repeating geometry or observing a different asset generation.
    pub(crate) fn local_geometry_sample_with_assets(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
    ) -> Option<(
        super::vision::LocalGeometrySample,
        Vec<(PathBuf, AssetIdentity)>,
    )> {
        let mut assets = Vec::new();
        let sample = self.local_geometry_sample_capture(map_id, points, Some(&mut assets))?;
        (!assets.is_empty()).then_some((sample, assets))
    }

    fn local_geometry_sample_capture(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
        assets: Option<&mut Vec<(PathBuf, AssetIdentity)>>,
    ) -> Option<super::vision::LocalGeometrySample> {
        if points.is_empty() || points.len() > super::vision::MAX_LOCAL_VISION_POINTS {
            return None;
        }
        let started_at = Instant::now();
        let mut used = Vec::new();
        let (samples, exact_surfaces) = self
            .cached_surface_evidence(map_id, points, Some(&mut used))
            .into_iter()
            .unzip();
        let mut evidence = super::vision::LocalGeometrySample::new(started_at, samples);
        evidence.exact_surfaces = exact_surfaces;

        if let Some(assets) = assets {
            assets.extend(used.iter().cloned());
        }
        evidence.asset_evidence = Some(
            used.into_iter()
                .map(|(path, (len, stamp))| (path, (len, stamp.into())))
                .collect(),
        );
        Some(evidence)
    }

    /// A named, reciprocal portal must cover the whole executed chord on
    /// the two exact cells. Passing close to their corner isn't sufficient.
    pub(crate) fn supported_portal_chord(
        &self,
        map: u32,
        pair: [super::surface::RouteSurface; 2],
        points: [wow_domain::Vec3; 2],
    ) -> bool {
        let check = || {
            let [left, right] = pair;
            if left.identity.tile != right.identity.tile
                || left.asset_identity != right.asset_identity
            {
                return None;
            }
            let mut batch = GeometryBatch::new(self, map);
            let [a, b] = points.map(|p| [p.x, p.y, p.z]);
            let tile = batch.tile_at(a)?;
            if !pair.iter().all(|&s| tile.matches_surface(map, s)) {
                return None;
            }
            let tile = &tile.geometry;
            let chord = [
                DetourPoint::from_wow(a[0], a[1], a[2]).ok()?,
                DetourPoint::from_wow(b[0], b[1], b[2]).ok()?,
            ];
            let (start, exit) =
                footprint_interval(chord, &tile.polygon_points(left.identity.polygon)?)?;
            let (enter, end) =
                footprint_interval(chord, &tile.polygon_points(right.identity.polygon)?)?;
            (start == 0. && exit >= enter && end == 1. && batch.is_current()).then_some(())
        };
        check().is_some()
    }

    /// Every executed sample must lie in the same current convex cell. Its
    /// complete intervening chords are then contained; point-nearness is not
    /// evidence of an open passage outside the footprint.
    pub(crate) fn contained_in_ground_footprint(
        &self,
        map: u32,
        s: super::surface::RouteSurface,
        path: &[wow_domain::Vec3],
    ) -> bool {
        let check = || {
            let first = *path.first()?;
            let mut batch = GeometryBatch::new(self, map);
            let tile = batch.tile_at([first.x, first.y, first.z])?;
            if !tile.matches_surface(map, s) {
                return None;
            }
            let poly = tile.geometry.polygon_points(s.identity.polygon)?;
            for p in path {
                let p = DetourPoint::from_wow(p.x, p.y, p.z).ok()?;
                if footprint_interval([p, p], &poly) != Some((0., 1.)) {
                    return None;
                }
            }
            batch.is_current().then_some(())
        };
        check().is_some()
    }

    /// Advisory only. A generated waypoint just off both neighboring footprints
    /// can miss a finite portal. Both alternate chords must be completely
    /// inside their respective convex walkable ground polygons. No off-mesh
    /// or different-floor cell authorizes a replacement.
    pub(crate) fn supported_portal_turn(
        &self,
        map: u32,
        points: [wow_domain::Vec3; 3],
        surfaces: [super::surface::RouteSurface; 3],
    ) -> Option<wow_domain::Vec3> {
        let [left, mid, right] = surfaces;
        if left.identity.map_id != map
            || right.identity.map_id != map
            || mid.identity != right.identity
            || left.identity == right.identity
            || left.identity.tile != right.identity.tile
            || left.asset_identity != right.asset_identity
            || mid.asset_identity != right.asset_identity
            || !surfaces
                .iter()
                .all(|p| p.kind == super::surface::SurfaceKind::Ground)
        {
            return None;
        }
        let [a, b, c] = points.map(|p| [p.x, p.y, p.z]);
        let mut batch = GeometryBatch::new(self, map);
        let tile = batch.tile_at(a)?;
        if !surfaces.iter().all(|&s| tile.matches_surface(map, s)) {
            return None;
        }
        let tile = &tile.geometry;
        let l = left.identity.polygon;
        let r = right.identity.polygon;
        if !tile
            .polygons
            .get(l)?
            .neighbors
            .iter()
            .any(|&id| usize::from(id) == r + 1)
        {
            return None;
        }
        let lp = tile.polygon_points(l)?;
        let rp = tile.polygon_points(r)?;
        let [a, b, c] = [a, b, c].map(|p| DetourPoint::from_wow(p[0], p[1], p[2]).ok());
        let (a, b, c) = (a?, b?, c?);
        let inside = |p, poly: &[DetourPoint]| footprint_interval([p, p], poly) == Some((0., 1.));
        if !inside(a, &lp) || !inside(c, &rp) || inside(b, &lp) || inside(b, &rp) {
            return None;
        }
        // Never infer a negative if another compatible ground polygon actually
        // contains the sample. Radius zero requests this point's spatial bucket.
        let (bx, by, bz) = b.to_wow();
        for id in tile.nearby_with_extent([bx, by, bz], 0.) {
            let p = &tile.polygons[id];
            if p.walkable(false)
                && super::surface::SurfaceKind::from_flags(p.flags)
                    == super::surface::SurfaceKind::Ground
                && inside(b, &tile.polygon_points(id)?)
                && tile
                    .surface_height(id, b.x, b.z)
                    .is_some_and(|h| (h - b.y).abs() <= crate::vmap::FLOOR_MATCH_YARDS)
            {
                return None;
            }
        }
        let mut common = lp.iter().filter(|p| rp.contains(p));
        let (v, w) = (common.next()?, common.next()?);
        if common.next().is_some() {
            return None;
        }
        let near = |p: &DetourPoint| (p.x - b.x).hypot(p.z - b.z);
        let v = if near(v) < near(w) { v } else { w };
        if footprint_interval([a, *v], &lp) != Some((0., 1.))
            || footprint_interval([*v, c], &rp) != Some((0., 1.))
            || !batch.is_current()
        {
            return None;
        }
        let (x, y, z) = v.to_wow();
        Some(wow_domain::Vec3::new(x, y, z))
    }

    // Two non-neighbor ground polygons can touch at just one vertex. A
    // short chord can leave the mesh and return between consecutive probes.
    // Use the actual convex footprints, without nearest-point tolerance.
    pub(crate) fn unsupported_corner(
        &self,
        map: u32,
        points: &[[f32; 3]],
        surfaces: &[Option<super::surface::RouteSurface>],
    ) -> Option<wow_domain::Vec3> {
        for (pair, hits) in points.windows(2).zip(surfaces.windows(2)) {
            let [Some(a), Some(b)] = hits else { continue };
            if a.identity == b.identity
                || a.identity.tile != b.identity.tile
                || a.asset_identity != b.asset_identity
            {
                continue;
            }
            let mut batch = GeometryBatch::new(self, map);
            let queried = batch.tile_at(pair[0])?;
            if queried.identity != a.asset_identity {
                continue;
            }
            let tile = &queried.geometry;
            let left = tile.polygons.get(a.identity.polygon)?;
            if left
                .neighbors
                .iter()
                .any(|&neighbor| usize::from(neighbor) == b.identity.polygon + 1)
            {
                continue;
            }
            let av = tile.polygon_points(a.identity.polygon)?;
            let bv = tile.polygon_points(b.identity.polygon)?;
            let mut common = av.iter().filter(|p| bv.contains(p));
            let Some(vertex) = common.next() else {
                continue;
            };
            if common.next().is_some() {
                continue;
            }
            let (x, y, z) = vertex.to_wow();
            let f = |p: [f32; 3]| DetourPoint::from_wow(p[0], p[1], p[2]).ok();
            let chord = [f(pair[0])?, f(pair[1])?];
            let Some((_, exit)) = footprint_interval(chord, &av) else {
                continue;
            };
            let Some((entry, _)) = footprint_interval(chord, &bv) else {
                continue;
            };
            if exit >= entry {
                continue;
            }
            let mut spans = Vec::new();
            for id in tile.nearby_with_extent(
                pair[0],
                (pair[1][0] - pair[0][0]).hypot(pair[1][1] - pair[0][1]),
            ) {
                if id == a.identity.polygon || id == b.identity.polygon {
                    continue;
                }
                let p = &tile.polygons[id];
                if !p.walkable(false)
                    || super::surface::SurfaceKind::from_flags(p.flags)
                        != super::surface::SurfaceKind::Ground
                {
                    continue;
                }
                let Some((start, end)) = footprint_interval(chord, &tile.polygon_points(id)?)
                else {
                    continue;
                };
                if start >= entry || end <= exit {
                    continue;
                }
                // A filled adjoining cell on this floor removes the gap.
                let t = ((start.max(exit) + end.min(entry)) * 0.5) as f32;
                let h = tile.surface_height(
                    id,
                    chord[0].x + t * (chord[1].x - chord[0].x),
                    chord[0].z + t * (chord[1].z - chord[0].z),
                );
                if h.is_some_and(|h| (h - z).abs() <= crate::vmap::FLOOR_MATCH_YARDS) {
                    spans.push((start, end));
                }
            }
            spans.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut covered = exit;
            for (start, end) in spans {
                if start > covered {
                    break;
                }
                covered = covered.max(end);
            }
            if covered < entry && batch.is_current() {
                return Some(wow_domain::Vec3::new(x, y, z));
            }
        }
        None
    }

    /// Only named assets from this exact executable strip. No reprojection or
    /// corridor graph rebuild, and a foreign tile cannot share another's ID.
    pub(crate) fn checked_route_assets_current(
        &self,
        map_id: u32,
        points: &[wow_domain::Vec3],
        surfaces: &[Option<super::surface::RouteSurface>],
    ) -> bool {
        if points.len() != surfaces.len() || points.len() < 2 {
            return false;
        }
        let mut batch = GeometryBatch::new(self, map_id);
        for (i, (point, surface)) in points.iter().zip(surfaces).enumerate() {
            let Some(surface) = surface else {
                // Existing checked metadata fallback permits only an absent
                // origin. The actual first-leg proof still owns this contact.
                if i == 0 {
                    continue;
                }
                return false;
            };
            if surface.identity.map_id != map_id
                || surface.kind != SurfaceKind::Ground
                || !batch
                    .tile_at([point.x, point.y, point.z])
                    .is_some_and(|tile| {
                        tile.identity == surface.asset_identity
                            && [
                                tile.geometry.header.x,
                                tile.geometry.header.y,
                                tile.geometry.header.layer,
                            ] == surface.identity.tile
                    })
            {
                return false;
            }
        }
        batch.is_current()
    }

    /// Sample route-local tiles. Missing or malformed tiles are unknown, not
    /// obstacles. Tile identities are checked against disk and refreshed when
    /// needed; this does not perform a route search.
    pub fn cached_surface_samples(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
    ) -> Vec<LocalSurfaceSample> {
        self.cached_surface_evidence(map_id, points, None)
            .into_iter()
            .map(|(sample, _)| sample)
            .collect()
    }

    fn cached_surface_evidence(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
        assets: Option<&mut Vec<(PathBuf, AssetIdentity)>>,
    ) -> Vec<(LocalSurfaceSample, Option<super::surface::RouteSurface>)> {
        let mut batch = GeometryBatch::new(self, map_id);
        let samples = points
            .iter()
            .map(|point| {
                let queried = batch.tile_at(*point);
                let probe = DetourPoint::from_wow(point[0], point[1], point[2]);
                match (queried, probe) {
                    (Some(queried), Ok(probe)) => {
                        let tile = &queried.geometry;
                        // Exact-step probes use the same indexed candidate set
                        // as advisory surface sensing but a floor-match bound,
                        // not the wider diagnostic scan window.
                        let nearest = tile.nearest_polygon_in(
                            probe,
                            0.05,
                            crate::vmap::FLOOR_MATCH_YARDS,
                            false,
                            tile.nearby(*point),
                        );
                        let exact = nearest.as_ref().and_then(|nearest| {
                            let polygon = tile.polygons.get(nearest.polygon)?;
                            let kind = super::surface::SurfaceKind::from_flags(polygon.flags);
                            (kind == super::surface::SurfaceKind::Ground).then_some(
                                super::surface::RouteSurface {
                                    identity: SurfaceIdentity {
                                        map_id,
                                        tile: [tile.header.x, tile.header.y, tile.header.layer],
                                        polygon: nearest.polygon,
                                    },
                                    asset_identity: queried.identity,
                                    height: nearest.point.to_wow().2,
                                    kind,
                                    flags: polygon.flags,
                                    area: polygon.area,
                                },
                            )
                        });
                        (
                            LocalSurfaceSample {
                                available: true,
                                height: nearest.as_ref().map(|nearest| nearest.point.to_wow().2),
                                tile: Some([tile.header.x, tile.header.y, tile.header.layer]),
                                polygon: nearest.map(|nearest| nearest.polygon),
                            },
                            exact,
                        )
                    }
                    _ => (LocalSurfaceSample::unavailable(), None),
                }
            })
            .collect();
        if batch.is_current() {
            if let Some(assets) = assets {
                assets.extend(
                    batch
                        .tiles
                        .values()
                        .flatten()
                        .map(|tile| (tile.path.clone(), tile.identity)),
                );
            }
            samples
        } else {
            vec![(LocalSurfaceSample::unavailable(), None); points.len()]
        }
    }

    /// Recheck the exact identities captured by a positive support sample.
    /// Reject another floor, stale assets, and unproved surface transitions.
    pub(crate) fn exact_ground_support_current(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
        surfaces: &[super::surface::RouteSurface],
        stopped: &dyn Fn() -> bool,
    ) -> bool {
        use super::surface::SurfaceKind;
        if points.is_empty() || points.len() != surfaces.len() {
            return false;
        }
        let mut batch = GeometryBatch::new(self, map_id);
        for (point, surface) in points.iter().zip(surfaces) {
            if stopped() || surface.kind != SurfaceKind::Ground || surface.identity.map_id != map_id
            {
                return false;
            }
            let Some(queried) = batch.tile_at(*point) else {
                return false;
            };
            let tile = &queried.geometry;
            if queried.identity != surface.asset_identity
                || [tile.header.x, tile.header.y, tile.header.layer] != surface.identity.tile
            {
                return false;
            }
            let Ok(probe) = DetourPoint::from_wow(point[0], point[1], point[2]) else {
                return false;
            };
            let Some(poly) = tile.polygons.get(surface.identity.polygon) else {
                return false;
            };
            if SurfaceKind::from_flags(poly.flags) != SurfaceKind::Ground
                || poly.flags != surface.flags
                || poly.area != surface.area
            {
                return false;
            }
            let Some(selected) = tile.nearest_polygon_in(
                probe,
                0.05,
                crate::vmap::FLOOR_MATCH_YARDS,
                false,
                tile.nearby(*point),
            ) else {
                return false;
            };
            if selected.polygon != surface.identity.polygon
                || selected.point.to_wow().2 != surface.height
            {
                return false;
            }
            // Adjacent equal-height edge contacts can name either polygon.
            // Independently overlapping/stacked supports are ambiguous.
            for other in tile.nearby(*point) {
                if stopped() {
                    return false;
                }
                if other == selected.polygon {
                    continue;
                }
                let Some(hit) = tile.nearest_polygon_in(
                    probe,
                    0.05,
                    crate::vmap::FLOOR_MATCH_YARDS,
                    false,
                    [other],
                ) else {
                    continue;
                };
                let other_id = SurfaceIdentity {
                    polygon: other,
                    ..surface.identity
                };
                if !crate::vmap::FloorCache::contact_matches_pose(
                    hit.point.to_wow().2,
                    wow_domain::Vec3::new(point[0], point[1], surface.height),
                ) || self
                    .adjacent_ground_surfaces(
                        map_id,
                        [*point, *point],
                        [surface.identity, other_id],
                    )
                    .is_none()
                {
                    return false;
                }
            }
        }
        for (p, s) in points.windows(2).zip(surfaces.windows(2)) {
            if stopped()
                || (s[0].identity != s[1].identity
                    && self
                        .adjacent_ground_surfaces(
                            map_id,
                            [p[0], p[1]],
                            [s[0].identity, s[1].identity],
                        )
                        .is_none())
            {
                return false;
            }
        }
        !stopped() && batch.is_current()
    }

    /// Attach the exact navmesh floor to accepted route points. Route points
    /// were projected onto these tiles during path construction, so Z is used
    /// to disambiguate bridges, basements, and stacked interiors. A route tile
    /// that was evicted from the small hot cache is loaded again explicitly.
    /// Exact current sampled ground surfaces on the same tile: either the
    /// identical polygon or an actual reciprocal Detour portal. Unproved
    /// adjacency is not a passage; crossing still needs body/feet proof.
    pub(crate) fn adjacent_ground_surfaces(
        &self,
        map: u32,
        points: [[f32; 3]; 2],
        surfaces: [super::surface::SurfaceIdentity; 2],
    ) -> Option<Option<[wow_domain::Vec3; 2]>> {
        let mut batch = GeometryBatch::new(self, map);
        let first = batch.tile_at(points[0])?;
        let tile = first.geometry.clone();
        let second = batch.tile_at(points[1])?;
        if !Arc::ptr_eq(&tile, &second.geometry) {
            return None;
        }
        let tile_id = [
            tile.tile.header.x,
            tile.tile.header.y,
            tile.tile.header.layer,
        ];
        if surfaces
            .iter()
            .any(|surface| surface.map_id != map || surface.tile != tile_id)
        {
            return None;
        }
        let a = surfaces[0].polygon;
        let b = surfaces[1].polygon;
        let pa = tile.tile.polygons.get(a)?;
        let pb = tile.tile.polygons.get(b)?;
        if [pa, pb].iter().any(|poly| {
            !poly.walkable(false)
                || super::surface::SurfaceKind::from_flags(poly.flags)
                    != super::surface::SurfaceKind::Ground
        }) || !batch.is_current()
        {
            return None;
        }
        if a == b {
            return Some(None);
        }
        let edge = pa
            .neighbors
            .iter()
            .position(|&neighbor| usize::from(neighbor) == b + 1)?;
        let reverse = pb
            .neighbors
            .iter()
            .position(|&neighbor| usize::from(neighbor) == a + 1)?;
        let portal = polygon_edge(&tile.tile, a, edge).ok()?;
        let back = polygon_edge(&tile.tile, b, reverse).ok()?;
        if !same_portal(portal, back) {
            return None;
        }
        Some(Some(portal.map(|point| {
            let (x, y, z) = point.to_wow();
            wow_domain::Vec3::new(x, y, z)
        })))
    }

    pub fn route_surfaces(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
    ) -> Vec<Option<super::surface::RouteSurface>> {
        self.route_surfaces_cancellable(map_id, points, &|| false)
            .unwrap_or_else(|_| vec![None; points.len()])
    }

    pub fn route_surfaces_cancellable(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<Vec<Option<super::surface::RouteSurface>>> {
        crate::timing::measure(
            |t| &mut t.surface_projection_us,
            || {
                self.route_surfaces_bounded_cancellable(map_id, points, None, is_cancelled)
                    .map(|(surfaces, _complete)| surfaces)
            },
        )
    }

    /// Attach route surfaces without allowing optional floor metadata to hold a
    /// validated route indefinitely. When the optional point limit is reached, the remaining
    /// entries are left as `None`; movement already treats missing route-surface
    /// metadata as a request to use the existing terrain/VMap fallback path.
    ///
    /// Dense route points usually stay on the same polygon for several samples.
    /// Reuse the previous polygon when it still contains the next point instead
    /// of running a full nearest-polygon query for every sub-yard waypoint.
    pub fn route_surfaces_bounded_cancellable(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
        max_points: Option<usize>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(Vec<Option<super::surface::RouteSurface>>, bool)> {
        if is_cancelled() {
            return Err(super::NavigationError::Cancelled.into());
        }
        let mut batch = GeometryBatch::new(self, map_id);
        let mut surfaces = Vec::with_capacity(points.len());
        let mut previous = None::<super::surface::RouteSurface>;
        let mut complete = true;

        for point in points {
            if is_cancelled() {
                return Err(super::NavigationError::Cancelled.into());
            }
            if max_points.is_some_and(|limit| surfaces.len() >= limit) {
                complete = false;
                break;
            }

            let surface = (|| {
                let queried = batch.tile_at(*point)?;
                let tile = &queried.geometry;
                let probe = DetourPoint::from_wow(point[0], point[1], point[2]).ok()?;
                let tile_identity = [tile.header.x, tile.header.y, tile.header.layer];

                if let Some(previous_surface) = previous
                    && previous_surface.identity.map_id == map_id
                    && previous_surface.identity.tile == tile_identity
                    && previous_surface.asset_identity == queried.identity
                    && let Some(closest) =
                        tile.closest_point_on_polygon(previous_surface.identity.polygon, probe)
                {
                    let horizontal = (closest.x - probe.x).hypot(closest.z - probe.z);
                    let vertical = (closest.y - probe.y).abs();
                    if horizontal <= 0.10
                        && vertical <= 0.75
                        && let Some(polygon) = tile.polygons.get(previous_surface.identity.polygon)
                    {
                        return Some(super::surface::RouteSurface {
                            identity: previous_surface.identity,
                            asset_identity: queried.identity,
                            height: closest.to_wow().2,
                            kind: super::surface::SurfaceKind::from_flags(polygon.flags),
                            flags: polygon.flags,
                            area: polygon.area,
                        });
                    }
                }

                let nearest = tile.nearest_polygon_in(
                    probe,
                    0.10,
                    0.75,
                    true,
                    tile.nearby_with_extent(*point, 0.10),
                )?;
                let polygon = tile.polygons.get(nearest.polygon)?;
                Some(super::surface::RouteSurface {
                    identity: super::surface::SurfaceIdentity {
                        map_id,
                        tile: tile_identity,
                        polygon: nearest.polygon,
                    },
                    asset_identity: queried.identity,
                    height: nearest.point.to_wow().2,
                    kind: super::surface::SurfaceKind::from_flags(polygon.flags),
                    flags: polygon.flags,
                    area: polygon.area,
                })
            })();
            if is_cancelled() {
                return Err(super::NavigationError::Cancelled.into());
            }
            previous = surface;
            surfaces.push(surface);
        }

        if !batch.is_current() {
            surfaces.clear();
            complete = false;
        }
        surfaces.resize(points.len(), None);
        Ok((surfaces, complete))
    }

    /// Re-project a moving point onto one already-authorized route polygon.
    /// This preserves floor identity between sparse execution waypoints.
    pub fn height_on_route_surface(
        &self,
        surface: super::surface::RouteSurface,
        point: [f32; 3],
    ) -> Option<f32> {
        if !point.iter().all(|value| value.is_finite()) {
            return None;
        }
        let mut batch = GeometryBatch::new(self, surface.identity.map_id);
        let queried = batch.tile_at(point)?;
        let tile = &queried.geometry;
        if [tile.header.x, tile.header.y, tile.header.layer] != surface.identity.tile
            || queried.identity != surface.asset_identity
        {
            return None;
        }
        let probe = DetourPoint::from_wow(point[0], point[1], point[2]).ok()?;
        let closest = tile.closest_point_on_polygon(surface.identity.polygon, probe)?;
        let horizontal = (closest.x - probe.x).hypot(closest.z - probe.z);
        let vertical = (closest.y - probe.y).abs();
        (horizontal <= 0.75 && vertical <= 2.0 && batch.is_current()).then_some(closest.to_wow().2)
    }

    /// Same-tile turns off either end of a current portal, on its far
    /// polygon. A connected boundary is a hint only, never body clearance.
    pub(crate) fn adjacent_ground_turns(
        &self,
        owner: super::surface::RouteSurface,
        boundary: [wow_domain::Vec3; 2],
        inset: f32,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Option<Vec<[wow_domain::Vec3; 2]>> {
        use wow_domain::Vec3;
        let [a, b] = boundary;
        let mut batch = GeometryBatch::new(self, owner.identity.map_id);
        let mid =
            |a: Vec3, b: Vec3| Vec3::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5, (a.z + b.z) * 0.5);
        let m = mid(a, b);
        let tile = batch.tile_at([m.x, m.y, m.z])?;
        if stop() || tile.identity != owner.asset_identity {
            return None;
        }
        let tile = &tile.geometry;
        let index = owner.identity.polygon;
        if [tile.header.x, tile.header.y, tile.header.layer] != owner.identity.tile {
            return None;
        }
        let polygon = tile.polygons.get(index)?;
        if polygon.flags != owner.flags
            || polygon.area != owner.area
            || owner.kind != SurfaceKind::Ground
        {
            return None;
        }
        let world = |p: DetourPoint| {
            let (x, y, z) = p.to_wow();
            Vec3::new(x, y, z)
        };
        let mut out = Vec::new();
        let mut lateral = Vec::new();
        for (i, &link) in polygon.neighbors.iter().enumerate() {
            if stop() {
                return None;
            }
            if link == 0 || link & EXTERNAL_LINK != 0 {
                continue;
            }
            let next = usize::from(link) - 1;
            let neighbor = tile.polygons.get(next)?;
            let edge = polygon_edge(tile, index, i).ok()?;
            let [u, v] = edge.map(world);
            if [u, v] == [a, b]
                || [u, v] == [b, a]
                || SurfaceKind::from_flags(neighbor.flags) != SurfaceKind::Ground
                || !neighbor.neighbors.iter().enumerate().any(|(j, &back)| {
                    usize::from(back) == index + 1
                        && polygon_edge(tile, next, j).is_ok_and(|e| same_portal(edge, e))
                })
            {
                continue;
            }
            let fraction = if u == a || v == a {
                inset
            } else if u == b || v == b {
                1. - inset
            } else {
                continue;
            };
            let contact = Vec3::new(
                a.x + (b.x - a.x) * fraction,
                a.y + (b.y - a.y) * fraction,
                a.z + (b.z - a.z) * fraction,
            );
            // Keep the original midpoint first. A broad receiving edge can
            // admit a different lateral contact without admitting the unsafe
            // chord that failed. Measure the alternatives from the shared
            // corner so the ordering is independent of polygon winding.
            // These are only hints; the worker must prove the entire directed
            // rejoin and an independently checked onward continuation.
            let shared = if u == a || u == b { u } else { v };
            let other = if shared == u { v } else { u };
            for exit_fraction in [0.5_f32, 0.75, 0.25] {
                if stop() {
                    return None;
                }
                let exit = if exit_fraction == 0.5 {
                    mid(u, v)
                } else {
                    Vec3::new(
                        shared.x + (other.x - shared.x) * exit_fraction,
                        shared.y + (other.y - shared.y) * exit_fraction,
                        shared.z + (other.z - shared.z) * exit_fraction,
                    )
                };
                if !out.contains(&[contact, exit])
                    && !lateral.contains(&[contact, exit])
                    && [contact, exit].iter().all(|p| {
                        self.exact_own_ground_surface_current(owner, [p.x, p.y, p.z])
                            .is_some()
                    })
                {
                    if exit_fraction == 0.5 {
                        out.push([contact, exit]);
                    } else {
                        lateral.push([contact, exit]);
                    }
                }
            }
        }
        // Preserve all legacy midpoint proposals before their lateral variants.
        out.extend(lateral);
        (!stop() && batch.is_current()).then_some(out)
    }

    /// Exact explicit route-surface support for a known directed portal
    /// bracket, never a nearest-floor selection. Match current asset, own
    /// polygon flags/area and the existing .05 horizontal / floor band.
    pub(crate) fn exact_own_ground_surface_current(
        &self,
        surface: super::surface::RouteSurface,
        point: [f32; 3],
    ) -> Option<super::surface::RouteSurface> {
        let mut batch = GeometryBatch::new(self, surface.identity.map_id);
        let queried = batch.tile_at(point)?;
        let tile = &queried.geometry;
        if queried.identity != surface.asset_identity
            || [tile.header.x, tile.header.y, tile.header.layer] != surface.identity.tile
        {
            return None;
        }
        let polygon = tile.polygons.get(surface.identity.polygon)?;
        if surface.kind != SurfaceKind::Ground
            || SurfaceKind::from_flags(polygon.flags) != SurfaceKind::Ground
            || polygon.flags != surface.flags
            || polygon.area != surface.area
        {
            return None;
        }
        let probe = DetourPoint::from_wow(point[0], point[1], point[2]).ok()?;
        let closest = tile.closest_point_on_polygon(surface.identity.polygon, probe)?;
        if (closest.x - probe.x).hypot(closest.z - probe.z) > 0.05
            || (closest.y - probe.y).abs() > crate::vmap::FLOOR_MATCH_YARDS
            || !batch.is_current()
        {
            return None;
        }
        Some(super::surface::RouteSurface {
            height: closest.to_wow().2,
            ..surface
        })
    }

    /// Observe alternative surfaces and load the endpoint tile when needed.
    /// Ranking is advisory; route connectivity and independent collision must
    /// still authorize any correction before movement uses it.
    pub fn surface_candidates(
        &self,
        map_id: u32,
        probes: &[super::surface::SurfaceProbe],
    ) -> Vec<super::surface::SurfaceObservation> {
        self.surface_candidates_with_assets(map_id, probes).0
    }

    pub(crate) fn surface_candidates_with_assets(
        &self,
        map_id: u32,
        probes: &[super::surface::SurfaceProbe],
    ) -> (
        Vec<super::surface::SurfaceObservation>,
        Option<Vec<(PathBuf, AssetIdentity)>>,
    ) {
        let mut batch = GeometryBatch::new(self, map_id);
        let observations = probes
            .iter()
            .map(|probe| {
                let tile = batch.tile_at(probe.point).map(|tile| &tile.geometry);
                super::surface::observe_indexed_surface(map_id, tile, probe)
            })
            .collect();
        if batch.is_current() {
            let assets = batch
                .tiles
                .values()
                .flatten()
                .map(|tile| (tile.path.clone(), tile.identity))
                .collect();
            (observations, Some(assets))
        } else {
            (
                probes
                    .iter()
                    .map(|probe| super::surface::observe_indexed_surface(map_id, None, probe))
                    .collect(),
                None,
            )
        }
    }

    /// Observe alternative surfaces, checking cached tile identities against
    /// disk. Ranking is advisory; neither route connectivity nor independent
    /// collision is inferred.
    pub fn cached_surface_candidates(
        &self,
        map_id: u32,
        probes: &[super::surface::SurfaceProbe],
    ) -> Vec<super::surface::SurfaceObservation> {
        self.surface_candidates(map_id, probes)
    }

    pub fn new(mmaps_dir: impl Into<PathBuf>) -> Result<Self> {
        Self::new_with_tuning(mmaps_dir, NavigationTuning::default())
    }

    pub fn new_with_tuning(
        mmaps_dir: impl Into<PathBuf>,
        tuning: NavigationTuning,
    ) -> Result<Self> {
        let mmaps_dir = mmaps_dir.into();
        if !mmaps_dir.is_dir() {
            bail!(
                "movement-map directory does not exist: {}",
                mmaps_dir.display()
            );
        }
        if !tuning.nearest_horizontal_yards.is_finite()
            || !tuning.nearest_vertical_yards.is_finite()
            || !tuning.destination_projection_horizontal_yards.is_finite()
            || tuning.nearest_horizontal_yards <= 0.0
            || tuning.nearest_vertical_yards <= 0.0
            || tuning.destination_projection_horizontal_yards < tuning.nearest_horizontal_yards
            || tuning.max_visited_nodes == 0
            || tuning.long_route_nodes_per_yard == 0
            || tuning.long_route_max_visited_nodes < tuning.max_visited_nodes
            || tuning.graph_cache_capacity == 0
        {
            bail!("navigation tuning is invalid");
        }
        Ok(Self {
            mmaps_dir,
            cache: Mutex::new(TileCache::new(DEFAULT_CACHE_TILES)),
            graphs: Mutex::new(VecDeque::new()),
            next_graph_id: AtomicU64::new(1),
            negative_routes: Mutex::new(VecDeque::new()),
            tuning,
        })
    }

    pub fn map_params(&self, map_id: u32) -> Result<NavMeshParams> {
        let path = self.mmaps_dir.join(format!("{map_id:03}.mmap"));
        let bytes = fs::read(&path)
            .with_context(|| format!("failed to read mmap parameters from {}", path.display()))?;
        NavMeshParams::parse(&bytes)
    }

    pub fn load_tile_path(&self, path: &Path) -> Result<MmapTile> {
        Ok(self.load_cached_tile(path)?.raw.clone())
    }

    fn load_cached_tile(&self, path: &Path) -> Result<Arc<CachedTile>> {
        self.load_cached_tile_with_status(path)
            .map(|(tile, _cache_hit)| tile)
    }

    fn load_cached_tile_with_status(&self, path: &Path) -> Result<(Arc<CachedTile>, bool)> {
        if path.parent() != Some(self.mmaps_dir.as_path())
            || path.extension().and_then(|value| value.to_str()) != Some("mmtile")
        {
            bail!("movement-map tile path is outside the configured directory");
        }
        let identity = asset_identity(path)
            .with_context(|| format!("failed to inspect movement-map tile {}", path.display()))?;
        if let Some(tile) = lock_recover(&self.cache, "navigation.tile_cache")
            .entries
            .get(path)
            .filter(|tile| tile.identity == identity)
            .cloned()
        {
            return Ok((tile, true));
        }
        if identity.0 > (MMAP_HEADER_SIZE + MAX_TILE_BYTES) as u64 {
            bail!("movement-map tile exceeds the input limit");
        }
        let tile =
            MmapTile::parse(&fs::read(path).with_context(|| {
                format!("failed to read movement-map tile {}", path.display())
            })?)?;
        if asset_identity(path) != Some(identity) {
            bail!("movement-map tile changed while loading it");
        }
        let tile = Arc::new(CachedTile {
            raw: tile,
            parsed: OnceLock::new(),
            identity,
        });
        let mut cache = lock_recover(&self.cache, "navigation.tile_cache");
        // Concurrent cold loads must converge on one parse cell.
        if let Some(existing) = cache
            .entries
            .get(path)
            .filter(|entry| entry.identity == identity)
            .cloned()
        {
            return Ok((existing, true));
        }
        cache.insert(path.to_owned(), tile.clone());
        Ok((tile, false))
    }

    fn load_tile_window(
        &self,
        map_id: u32,
        x: std::ops::RangeInclusive<i32>,
        y: std::ops::RangeInclusive<i32>,
        params: &NavMeshParams,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<LoadedTiles> {
        let mut loaded = LoadedTiles {
            tiles: Vec::new(),
            names: Vec::new(),
            identities: Vec::new(),
            cache_hits: 0,
            cache_misses: 0,
        };
        let mut coordinates = HashSet::new();
        for grid_x in x {
            for grid_y in y.clone() {
                ensure_route_not_cancelled(cancelled)?;
                // AzerothCore filenames use mapId + gridX + gridY.
                let path = self
                    .mmaps_dir
                    .join(format!("{map_id:03}{grid_x:02}{grid_y:02}.mmtile"));
                if !path.is_file() {
                    continue;
                }
                let (cached, hit) = self.load_cached_tile_with_status(&path)?;
                if hit {
                    loaded.cache_hits = loaded.cache_hits.saturating_add(1);
                } else {
                    loaded.cache_misses = loaded.cache_misses.saturating_add(1);
                }
                let tile = cached.parsed()?.tile.clone();
                validate_tile_coordinates(params, &tile)?;
                if !coordinates.insert((tile.header.x, tile.header.y, tile.header.layer)) {
                    bail!("movement-map tile coordinates are duplicated");
                }
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("<non-utf8>")
                    .to_owned();
                loaded
                    .identities
                    .push((name.clone(), cached.identity.0, cached.identity.1));
                loaded.names.push(name);
                loaded.tiles.push(tile);
            }
        }
        Ok(loaded)
    }

    /// Advisory query for at most four already-sampled ground openings.
    /// Reuse the route worker's immutable cached graph; do not build a graph
    /// or load new tiles on the sensing/movement lane. A cache/asset miss,
    /// ambiguity, incomplete component, or cancellation yields Unknown.
    pub(crate) fn goal_opening_topology(
        &self,
        map_id: u32,
        goal: wow_domain::Vec3,
        acceptable_range: f32,
        retained_goal: Option<(wow_domain::Vec3, super::surface::RouteSurface)>,
        openings: &[wow_domain::Vec3],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<GoalOpeningTopology> {
        // The graph routines enforce GOAL_REACHABILITY_NODE_LIMIT; the
        // advisory candidate list and cached tile window are already bounded.
        let stopped = cancelled;
        let openings = &openings[..openings.len().min(8)];
        let unknown = |reason| {
            openings
                .iter()
                .map(|&point| GoalOpeningTopology::unknown(point, reason))
                .collect()
        };
        if stopped() || !goal.is_finite() || !acceptable_range.is_finite() || acceptable_range < 0.
        {
            return unknown("budget_or_invalid_goal");
        }
        let tile_name = |point: wow_domain::Vec3| {
            let (x, y) = wow_grid(point.x, point.y).ok()?;
            Some(format!("{map_id:03}{x:02}{y:02}.mmtile"))
        };
        let goal_surface_point = retained_goal.map_or(goal, |(point, _)| point);
        let Some(goal_name) = tile_name(goal_surface_point) else {
            return unknown("goal_outside_map");
        };
        let graph = {
            let Ok(graphs) = self.graphs.try_lock() else {
                return unknown("graph_cache_busy");
            };
            graphs
                .iter()
                .filter(|entry| {
                    entry.key.0 == map_id
                        && !entry.key.1
                        && entry.key.2.iter().any(|(name, _, _)| *name == goal_name)
                })
                .max_by_key(|entry| {
                    openings
                        .iter()
                        .filter(|&&point| {
                            tile_name(point).is_some_and(|name| {
                                entry.key.2.iter().any(|(known, _, _)| *known == name)
                            })
                        })
                        .count()
                })
                .cloned()
        };
        let Some(entry) = graph else {
            return unknown("goal_graph_not_cached");
        };
        let params_path = self.mmaps_dir.join(format!("{map_id:03}.mmap"));
        let assets_current = || -> Result<(), &'static str> {
            if !entry
                .params_identity
                .is_some_and(|identity| asset_identity(&params_path) == Some(identity))
            {
                return Err("map_asset_missing_or_changed");
            }
            for (name, len, mtime) in &entry.key.2 {
                if stopped() {
                    return Err("topology_budget");
                }
                if asset_identity(&self.mmaps_dir.join(name)) != Some((*len, *mtime)) {
                    return Err("tile_asset_missing_or_changed");
                }
            }
            Ok(())
        };
        if let Err(reason) = assets_current() {
            return unknown(reason);
        }
        let cached_tiles = {
            let Ok(cache) = self.cache.try_lock() else {
                return unknown("tile_cache_busy");
            };
            entry
                .key
                .2
                .iter()
                .map(|(name, len, mtime)| {
                    let tile = cache.entries.get(&self.mmaps_dir.join(name))?;
                    (tile.identity == (*len, *mtime)).then(|| tile.clone())
                })
                .collect::<Option<Vec<_>>>()
        };
        let Some(cached_tiles) = cached_tiles else {
            return unknown("graph_tile_not_resident");
        };
        let Some(tiles) = cached_tiles
            .iter()
            .map(|tile| tile.parsed().ok())
            .collect::<Option<Vec<_>>>()
        else {
            return unknown("graph_tile_unavailable");
        };
        // Match exact sampled surface on the same tile asset, not nearest
        // projected geometry across a floor or wall.
        let surface = |point: wow_domain::Vec3,
                       retained: Option<super::surface::RouteSurface>|
         -> Result<PolygonRef, &'static str> {
            if stopped() {
                return Err("topology_budget");
            }
            if !point.is_finite() {
                return Err("nonfinite_surface");
            }
            let name = tile_name(point).ok_or("surface_outside_map")?;
            let tile_index = entry
                .key
                .2
                .iter()
                .position(|(known, _, _)| *known == name)
                .ok_or("surface_tile_outside_cached_graph")?;
            let tile = &tiles[tile_index];
            let observation = super::surface::observe_indexed_surface(
                map_id,
                Some(tile),
                &super::surface::SurfaceProbe {
                    point: [point.x, point.y, point.z],
                    raw_terrain_height: None,
                    route_height: None,
                    previous: None,
                },
            );
            if !observation.available {
                return Err("surface_tile_unavailable");
            }
            if observation.truncated {
                return Err("surface_observation_truncated");
            }
            if observation.candidate_count == 0 {
                return Err("surface_support_missing");
            }
            let height = super::vision::observed_ground_height(&observation)
                .ok_or("surface_floor_ambiguous_or_unsupported")?;
            let selected = observation
                .selected_candidate()
                .ok_or("surface_missing_or_ambiguous")?;
            if selected.horizontal_offset_yards > 0.05 {
                return Err("surface_horizontal_projection_required");
            }
            if (height - point.z).abs() > 0.25 {
                return Err("surface_floor_mismatch");
            }
            if selected.identity.tile
                != [
                    tile.tile.header.x,
                    tile.tile.header.y,
                    tile.tile.header.layer,
                ]
            {
                return Err("surface_identity_mismatch");
            }
            if let Some(retained) = retained {
                let (_, len, mtime) = &entry.key.2[tile_index];
                if retained.identity != selected.identity
                    || retained.asset_identity != (*len, *mtime)
                {
                    return Err("retained_goal_surface_changed");
                }
            }
            let poly = PolygonRef {
                tile: tile_index,
                polygon: selected.identity.polygon,
            };
            entry
                .graph
                .edges()
                .contains_key(&poly)
                .then_some(poly)
                .ok_or("surface_not_in_ground_graph")
        };
        let goal_poly = match surface(
            goal_surface_point,
            retained_goal.map(|(_, surface)| surface),
        ) {
            Ok(poly) => poly,
            Err(reason) => return unknown(reason),
        };
        let candidates: Vec<_> = openings.iter().map(|&point| surface(point, None)).collect();
        let ground = |poly: PolygonRef| {
            tiles
                .get(poly.tile)
                .filter(|tile| crate::vmap::GroundAgent::from_header(&tile.tile.header).is_some())
                .and_then(|tile| tile.tile.polygons.get(poly.polygon))
                .is_some_and(|polygon| {
                    polygon.walkable(false)
                        && super::surface::SurfaceKind::from_flags(polygon.flags)
                            == super::surface::SurfaceKind::Ground
                })
        };
        if !ground(goal_poly) {
            return unknown("unsupported_goal_agent_or_surface");
        }
        let wanted = candidates
            .iter()
            .filter_map(|candidate| candidate.as_ref().ok())
            .copied()
            .filter(|&candidate| entry.graph.same_component(candidate, goal_poly))
            .collect::<HashSet<_>>();
        let center =
            |poly: PolygonRef| tiles.get(poly.tile)?.tile.polygon_center(poly.polygon).ok();
        let reached = entry.graph.reaching_goal(
            goal_poly,
            &wanted,
            ground,
            |source, edge| {
                Some(super::graph::ground_portal_cost(
                    center(source)?,
                    edge.portal,
                    center(edge.to)?,
                ))
            },
            &stopped,
        );
        let goal_detour = DetourPoint::from_wow(goal.x, goal.y, goal.z).ok();
        let tile_views = tiles.iter().map(|tile| &tile.tile).collect::<Vec<_>>();
        let closed = |start| {
            closed_goal_component(
                &entry.graph,
                &tile_views,
                start,
                (goal_detour, acceptable_range),
                entry.complete_window,
                &ground,
                &stopped,
            )
        };
        let result = openings
            .iter()
            .zip(candidates)
            .map(|(&point, candidate)| {
                let poly = match candidate {
                    Ok(poly) => poly,
                    Err(reason) => return GoalOpeningTopology::unknown(point, reason),
                };
                if let Some(&cost) = reached.get(&poly) {
                    GoalOpeningTopology {
                        point,
                        connection: GoalConnection::Connected,
                        connected_route_cost: Some(cost),
                        reason: "directed_ground_portal_path",
                    }
                } else if stopped() {
                    GoalOpeningTopology::unknown(point, "topology_budget")
                } else if entry.graph.same_component(poly, goal_poly) {
                    GoalOpeningTopology::unknown(point, "directed_path_not_established")
                } else {
                    match closed(poly) {
                        Ok(()) => GoalOpeningTopology {
                            point,
                            connection: GoalConnection::ProvenDisconnected,
                            connected_route_cost: None,
                            reason: "closed_component_outside_arrival_range",
                        },
                        Err(reason) => GoalOpeningTopology::unknown(point, reason),
                    }
                }
            })
            .collect();
        if let Err(reason) = assets_current() {
            return unknown(reason);
        }
        result
    }

    pub fn route(
        &self,
        map_id: u32,
        start: (f32, f32, f32),
        end: (f32, f32, f32),
        allow_water: bool,
    ) -> Result<Vec<[f32; 3]>> {
        self.route_cancellable(map_id, start, end, allow_water, &|| false)
    }

    /// Compute a route while allowing the owning orchestration job to stop a
    /// superseded search. The callback is checked between tile loads, graph
    /// construction batches, direct-route samples, and A* node expansions.
    pub fn route_cancellable(
        &self,
        map_id: u32,
        start: (f32, f32, f32),
        end: (f32, f32, f32),
        allow_water: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<[f32; 3]>> {
        self.route_cancellable_observed(map_id, start, end, allow_water, cancelled, false)
            .map(|(points, _)| points)
    }

    pub(crate) fn route_cancellable_with_corridor(
        &self,
        map_id: u32,
        start: (f32, f32, f32),
        end: (f32, f32, f32),
        allow_water: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<(Vec<[f32; 3]>, Option<super::DirectedCorridor>)> {
        self.route_cancellable_observed(map_id, start, end, allow_water, cancelled, true)
    }

    fn route_cancellable_observed(
        &self,
        map_id: u32,
        start: (f32, f32, f32),
        end: (f32, f32, f32),
        allow_water: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
        capture: bool,
    ) -> Result<(Vec<[f32; 3]>, Option<super::DirectedCorridor>)> {
        ensure_route_not_cancelled(cancelled)?;
        let route_started = std::time::Instant::now();
        let start = DetourPoint::from_wow(start.0, start.1, start.2)?;
        if !end.0.is_finite() || !end.1.is_finite() || !end.2.is_finite() {
            bail!("navigation destination is not finite");
        }
        let end_probe = route_endpoint(end)?;
        let start_grid = wow_grid(start.to_wow().0, start.to_wow().1)?;
        let end_grid = wow_grid(end.0, end.1)?;
        let min_x = start_grid.0.min(end_grid.0).saturating_sub(1).max(0);
        let max_x = start_grid.0.max(end_grid.0).saturating_add(1).min(63);
        let min_y = start_grid.1.min(end_grid.1).saturating_sub(1).max(0);
        let max_y = start_grid.1.max(end_grid.1).saturating_add(1).min(63);
        let tile_count = usize::try_from(max_x - min_x + 1)?
            .checked_mul(usize::try_from(max_y - min_y + 1)?)
            .context("navigation tile window overflow")?;
        if tile_count > MAX_ROUTE_TILES {
            bail!("navigation route spans too many map tiles");
        }

        let params_path = self.mmaps_dir.join(format!("{map_id:03}.mmap"));
        let params_identity = asset_identity(&params_path);
        let params = self.map_params(map_id)?;
        let loaded =
            self.load_tile_window(map_id, min_x..=max_x, min_y..=max_y, &params, cancelled)?;
        let LoadedTiles {
            tiles,
            names: loaded_tile_names,
            identities: loaded_tile_identity,
            cache_hits: tile_cache_hits,
            cache_misses: tile_cache_misses,
        } = loaded;
        if tiles.is_empty() {
            bail!("no movement-map tiles are available for the route");
        }
        let start_wow = start.to_wow();
        let straight_line_yards = (end.0 - start_wow.0).hypot(end.1 - start_wow.1);
        let distance_budget = (straight_line_yards.ceil() as usize)
            .saturating_mul(self.tuning.long_route_nodes_per_yard);
        let search_node_budget = self
            .tuning
            .max_visited_nodes
            .max(distance_budget)
            .min(self.tuning.long_route_max_visited_nodes);
        tracing::debug!(
            map_id,
            wow_start_x = start.to_wow().0,
            wow_start_y = start.to_wow().1,
            wow_start_z = start.to_wow().2,
            wow_end_x = end.0,
            wow_end_y = end.1,
            wow_end_z = end.2,
            start_grid_x = start_grid.0,
            start_grid_y = start_grid.1,
            end_grid_x = end_grid.0,
            end_grid_y = end_grid.1,
            loaded_tiles = tiles.len(),
            tile_cache_hit = tile_cache_hits,
            tile_cache_miss = tile_cache_misses,
            metadata_calls_per_route = tile_cache_hits.saturating_add(tile_cache_misses),
            tile_names = ?loaded_tile_names,
            nearest_horizontal = self.tuning.nearest_horizontal_yards,
            nearest_vertical = self.tuning.nearest_vertical_yards,
            allow_water,
            straight_line_yards,
            search_node_budget,
            "navigation route probe"
        );
        let graph_started = std::time::Instant::now();
        tracing::debug!(
            map_id,
            tile_load_ms = route_started.elapsed().as_millis() as u64,
            loaded_tiles = tiles.len(),
            tile_cache_hit = tile_cache_hits,
            tile_cache_miss = tile_cache_misses,
            metadata_calls_per_route = tile_cache_hits.saturating_add(tile_cache_misses),
            "navigation tiles ready"
        );
        let capture_identity = capture.then(|| loaded_tile_identity.clone());
        let key = (map_id, allow_water, loaded_tile_identity);
        let cached = {
            let mut graphs = lock_recover(&self.graphs, "navigation graphs");
            graphs
                .iter()
                .position(|known| known.key == key && known.params_identity == params_identity)
                .map(|index| {
                    let entry = graphs.remove(index).expect("existing graph");
                    let id = entry.id;
                    let graph = entry.graph.clone();
                    graphs.push_back(entry);
                    (id, graph)
                })
        };
        let graph_cache_hit = cached.is_some();
        let (graph_id, graph) = match cached {
            Some(cached) => cached,
            None => {
                let graph = std::sync::Arc::new(build_graph(&tiles, allow_water, cancelled)?);
                ensure_route_not_cancelled(cancelled)?;
                let id = self.next_graph_id.fetch_add(1, AtomicOrdering::Relaxed);
                let mut graphs = lock_recover(&self.graphs, "navigation graphs");
                graphs.push_back(CachedGraph {
                    key,
                    id,
                    graph: graph.clone(),
                    complete_window: tiles.len() == tile_count,
                    params_identity: params_identity
                        .filter(|&identity| asset_identity(&params_path) == Some(identity)),
                });
                while graphs.len() > self.tuning.graph_cache_capacity {
                    graphs.pop_front();
                }
                (id, graph)
            }
        };
        tracing::debug!(
            map_id,
            graph_cache_hit,
            graph_cache_miss = !graph_cache_hit,
            graph_cache_capacity = self.tuning.graph_cache_capacity,
            graph_builds = if graph_cache_hit { 0usize } else { 1usize },
            graph_ms = graph_started.elapsed().as_millis() as u64,
            polygons = graph.len(),
            components = graph.component_count(),
            "navigation graph ready"
        );
        let negative_key = NegativeRouteKey::new(graph_id, start, end_probe);
        if let Some(error) = self.cached_negative_route(negative_key) {
            tracing::debug!(
                map_id,
                graph_id,
                negative_cache_hit = true,
                error = %error,
                "reusing short-lived deterministic navigation failure"
            );
            return Err(error.into());
        }
        let search_started = std::time::Instant::now();
        let mut trace = None;
        let result = route_loaded_tiles_with_graph_observed(
            &tiles,
            start,
            end_probe,
            allow_water,
            search_node_budget,
            &self.tuning,
            cancelled,
            Some(graph.as_ref()),
            capture && !allow_water,
            &mut trace,
        );
        ensure_route_not_cancelled(cancelled)?;
        if let Err(error) = &result
            && let Some(error) = navigation_error(error)
            && negative_route_cacheable(error)
        {
            self.record_negative_route(negative_key, error.clone());
        }
        tracing::debug!(
            map_id,
            negative_cache_hit = false,
            negative_cache_miss = true,
            a_star_searches = 1usize,
            route_stage_duration_ms = search_started.elapsed().as_millis() as u64,
            search_ms = search_started.elapsed().as_millis() as u64,
            total_ms = route_started.elapsed().as_millis() as u64,
            success = result.is_ok(),
            "navigation search finished"
        );
        result
            .map_err(|error| {
                tracing::warn!(
                    map_id,
                    wow_start_x = start.to_wow().0,
                    wow_start_y = start.to_wow().1,
                    wow_start_z = start.to_wow().2,
                    wow_end_x = end.0,
                    wow_end_y = end.1,
                    wow_end_z = end.2,
                    start_grid_x = start_grid.0,
                    start_grid_y = start_grid.1,
                    end_grid_x = end_grid.0,
                    end_grid_y = end_grid.1,
                    loaded_tiles = tiles.len(),
                    tile_names = ?loaded_tile_names,
                    nearest_horizontal = self.tuning.nearest_horizontal_yards,
                    nearest_vertical = self.tuning.nearest_vertical_yards,
                    allow_water,
                    straight_line_yards,
                    search_node_budget,
                    error = %error,
                    "navigation route failed"
                );
                error
            })
            .map(|points| {
                let corridor = trace.zip(capture_identity).zip(params_identity).and_then(
                    |((trace, identities), params)| {
                        super::corridor::capture_corridor(
                            trace,
                            map_id,
                            &tiles,
                            &identities,
                            &self.mmaps_dir,
                            params,
                            [start, end_probe],
                            &points,
                            cancelled,
                        )
                    },
                );
                (
                    points.into_iter().map(DetourPoint::to_wow_array).collect(),
                    corridor,
                )
            })
    }

    fn cached_negative_route(&self, key: NegativeRouteKey) -> Option<NavigationError> {
        // The key contains the immutable graph generation and exact endpoints.
        // Changed geometry uses a different key; elapsed time is not evidence.
        let failures = lock_recover(&self.negative_routes, "navigation negative routes");
        failures
            .iter()
            .rev()
            .find(|failure| failure.key == key)
            .map(|failure| failure.error.clone())
    }

    fn record_negative_route(&self, key: NegativeRouteKey, error: NavigationError) {
        if !negative_route_cacheable(&error) {
            return;
        }
        let mut failures = lock_recover(&self.negative_routes, "navigation negative routes");
        failures.retain(|failure| failure.key != key);
        failures.push_back(NegativeRouteFailure { key, error });
        while failures.len() > NEGATIVE_ROUTE_CACHE_CAPACITY {
            failures.pop_front();
        }
    }

    /// Project one semantic destination onto a nearby walkable mmap surface.
    /// This validates generated points, such as corpse-reclaim candidates,
    /// before another subsystem stores or acts on them.
    pub fn project_walkable_position(
        &self,
        map_id: u32,
        point: (f32, f32, f32),
        allow_water: bool,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<[f32; 3]> {
        ensure_route_not_cancelled(cancelled)?;
        let probe = route_endpoint(point)?;
        let (grid_x, grid_y) = wow_grid(point.0, point.1)?;
        let params = self.map_params(map_id)?;
        let tiles = self
            .load_tile_window(
                map_id,
                grid_x.saturating_sub(1).max(0)..=grid_x.saturating_add(1).min(63),
                grid_y.saturating_sub(1).max(0)..=grid_y.saturating_add(1).min(63),
                &params,
                cancelled,
            )?
            .tiles;
        if tiles.is_empty() {
            bail!("no movement-map tiles are available near the requested position");
        }
        let projected = nearest_loaded_polygon_with_extents(
            &tiles,
            probe,
            self.tuning.destination_projection_horizontal_yards,
            self.tuning.nearest_vertical_yards,
            allow_water,
        )
        .ok_or_else(|| {
            anyhow::Error::from(NavigationError::NoNearbyPolygon {
                endpoint: NavigationEndpoint::Position,
                detail: None,
            })
        })?;
        ensure_route_not_cancelled(cancelled)?;
        Ok(projected.1.to_wow_array())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixtureDirectory(PathBuf);

    impl FixtureDirectory {
        fn new() -> Self {
            static NEXT_FIXTURE_ID: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "wow-geometry-batch-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT_FIXTURE_ID.fetch_add(1, AtomicOrdering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn tile(&self, point: [f32; 3]) -> PathBuf {
            let (x, y) = wow_grid(point[0], point[1]).unwrap();
            self.0.join(format!("000{x:02}{y:02}.mmtile"))
        }
    }

    impl Drop for FixtureDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    // Real minimal MMAP/Detour bytes exercise the normal parser, cache and
    // indexed queries. A triangle and a quad have different asset lengths
    // but preserve the same polygon identity and support at the test point.
    fn flat_tile(vertices: &[[f32; 3]]) -> Vec<u8> {
        floor_tile(&[vertices])
    }

    fn floor_tile(floors: &[&[[f32; 3]]]) -> Vec<u8> {
        let count = floors.len() as u32;
        let vertex_count = floors.iter().map(|floor| floor.len() as u32).sum::<u32>();
        let mut payload = Vec::new();
        for value in [
            DETOUR_NAVMESH_MAGIC,
            DETOUR_VERSION,
            0,
            0,
            0,
            0,
            count,
            vertex_count,
            0,
            count,
            0,
            0,
            0,
            0,
            count,
        ] {
            payload.extend(value.to_le_bytes());
        }
        let max_y = floors
            .iter()
            .flat_map(|floor| floor.iter())
            .map(|v| v[1])
            .fold(0.0_f32, f32::max);
        for value in [2.0_f32, 0.5, 1.0, 0.0, 0.0, 0.0, 3.0, max_y, 3.0, 1.0] {
            payload.extend(value.to_le_bytes());
        }
        for vertex in floors.iter().flat_map(|floor| floor.iter()) {
            for value in vertex {
                payload.extend(value.to_le_bytes());
            }
        }
        let mut offset = 0_u16;
        for vertices in floors {
            payload.extend(0_u32.to_le_bytes());
            for index in 0..VERTICES_PER_POLYGON {
                let vertex = if index < vertices.len() {
                    offset + index as u16
                } else {
                    0
                };
                payload.extend(vertex.to_le_bytes());
            }
            payload.extend([0; VERTICES_PER_POLYGON * 2]);
            payload.extend(NAV_GROUND.to_le_bytes());
            payload.extend([vertices.len() as u8, 0]);
            offset += vertices.len() as u16;
        }
        for _ in floors {
            payload.extend([0; 12]);
        }
        let mut bytes = Vec::new();
        for value in [
            MMAP_MAGIC,
            DETOUR_VERSION,
            MMAP_VERSION_MIN,
            payload.len() as u32,
        ] {
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend([0; MMAP_HEADER_SIZE - 16]);
        bytes.extend(payload);
        bytes
    }

    #[test]
    #[ignore = "requires WOW_TEST_DATA with the captured Coldridge assets"]
    fn coldridge_support_matches_exhaustive_tile_scan() {
        use crate::vmap::{FLOOR_MATCH_YARDS, FloorCache, GroundAgent, StaticClearance};
        use wow_domain::Vec3;

        // Five original probes from the first rejected step after two checked strips.
        let points: [[f32; 3]; 5] =
            serde_json::from_str(include_str!("../../tests/fixtures/coldridge-support.json"))
                .unwrap();
        let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap());
        let nav = NavigationData::new(root.join("mmaps")).unwrap();
        let terrain = crate::terrain::TerrainSampler::new(root.join("maps")).unwrap();
        let vmaps = root.join("vmaps");
        let mut floor = FloorCache::default();
        let mut batch = GeometryBatch::new(&nav, 0);
        let tile = batch.tile_at(points[0]).unwrap();
        let mesh = &tile.geometry;
        let agent = GroundAgent::from_header(&mesh.header).unwrap();
        let step = points.map(|[x, y, z]| Vec3::new(x, y, z));
        let samples = nav.local_geometry_sample(0, &points).unwrap();
        assert_eq!(samples.points.len(), points.len());
        let boundary = samples.points[0].polygon.unwrap();
        for (i, [x, y, z]) in points.into_iter().enumerate() {
            let sample = &samples.points[i];
            let point = DetourPoint::from_wow(x, y, z).unwrap();
            let full = mesh.nearest_polygon(point, 0.05, FLOOR_MATCH_YARDS, false);
            assert!(sample.available);
            assert_eq!(sample.tile, samples.points[0].tile);
            assert_eq!(sample.polygon, full.as_ref().map(|p| p.polygon));
            assert_eq!(sample.height, full.map(|p| p.point.y));
            assert_eq!(sample.polygon, (i < 3).then_some(boundary));

            // Measure the edge independently of the spatial index. Never move the probe.
            let edge = mesh.closest_point_on_polygon(boundary, point).unwrap();
            let offset = (edge.x - point.x).abs().max((edge.z - point.z).abs());
            assert_eq!(offset <= 0.05, i < 3);
            assert!((edge.y - z).abs() <= FLOOR_MATCH_YARDS);
            let terrain_z = terrain.ground_height(0, x, y).unwrap();
            assert!(terrain_z - z > FLOOR_MATCH_YARDS);
            let support = floor
                .verified_support_height(&vmaps, 0, step[i], agent)
                .unwrap();
            assert!((support - z).abs() < FLOOR_MATCH_YARDS);
            eprintln!(
                "probe {i} polygon={:?} offset={offset} terrain={terrain_z} floor={support}",
                sample.polygon
            );

            // Test the original sweep and a separate control at measured floor height.
            for end in [step[i], Vec3::new(x, y, support)] {
                let (clearance, model) = floor.clearance_evidence(&vmaps, 0, step[0], end, agent);
                if i == 0 {
                    assert_eq!(clearance, StaticClearance::Clear);
                } else {
                    assert_eq!(clearance, StaticClearance::Blocked, "probe {i}");
                    assert_eq!(model.as_deref(), Some("Anvilmarpass.wmo.vmo"));
                }
            }
        }
    }

    #[test]
    fn exact_ground_support_rejects_stacked_ambiguous_or_replaced_geometry() {
        let root = FixtureDirectory::new();
        let point = [0.5, 0.5, 0.];
        let path = root.tile(point);
        let floor = [[0., 0., 0.], [3., 0., 0.], [3., 0., 3.], [0., 0., 3.]];
        let stacked = floor.map(|[x, _, z]| [x, 1., z]);
        fs::write(&path, flat_tile(&floor)).unwrap();
        let nav = NavigationData::new(&root.0).unwrap();
        let sample = nav.local_geometry_sample(0, &[point]).unwrap();
        let stored = sample.exact_surfaces[0].unwrap();
        assert!(nav.exact_ground_support_current(0, &[point], &[stored], &|| false));
        assert!(!nav.exact_ground_support_current(0, &[point], &[stored], &|| true));
        fs::write(&path, floor_tile(&[&floor, &stacked])).unwrap();
        let sample = nav.local_geometry_sample(0, &[point]).unwrap();
        let ambiguous = sample.exact_surfaces[0].unwrap();
        assert!(
            !nav.exact_ground_support_current(0, &[point], &[stored], &|| false),
            "stale asset"
        );
        assert!(
            !nav.exact_ground_support_current(0, &[point], &[ambiguous], &|| false),
            "stacked support must not provide route metadata"
        );
        fs::remove_file(path).unwrap();
        assert!(
            !nav.exact_ground_support_current(0, &[point], &[ambiguous], &|| false),
            "missing asset"
        );
    }

    #[test]
    fn goal_topology_closed_left_and_connected_right_with_away_facing_portals() {
        // Left is an isolated square. Right must first move away in X
        // through the U-shaped ordered polygon chain before reaching goal.
        let vertices = vec![
            [0., 0., 0.],
            [1., 0., 0.],
            [1., 0., 1.],
            [0., 0., 1.],
            [3., 0., 0.],
            [4., 0., 0.],
            [4., 0., 1.],
            [3., 0., 1.],
            [5., 0., 0.],
            [5., 0., 1.],
            [5., 0., 2.],
            [4., 0., 2.],
            [3., 0., 2.],
            [3., 0., 3.],
            [4., 0., 3.],
        ];
        let mut tile = test_tile(
            vertices,
            &[
                &[0, 1, 2, 3],
                &[4, 5, 6, 7],
                &[5, 8, 9, 6],
                &[6, 9, 10, 11],
                &[7, 6, 11, 12],
                &[12, 11, 14, 13],
            ],
        );
        tile.polygons[0].neighbors = vec![0, 0, 0, 0];
        // Directed edges, actual shared polygon portal boundaries.
        tile.polygons[1].neighbors = vec![0, 3, 0, 0];
        tile.polygons[2].neighbors = vec![0, 0, 4, 0];
        tile.polygons[3].neighbors = vec![0, 0, 0, 5];
        tile.polygons[4].neighbors = vec![0, 0, 6, 0];
        tile.polygons[5].neighbors = vec![0, 0, 0, 0];
        let poly = |polygon| PolygonRef { tile: 0, polygon };
        let graph = build_graph(&[tile.clone()], false, &|| false).unwrap();
        let wanted = HashSet::from([poly(0), poly(1), poly(3)]);
        let reached = graph.reaching_goal(poly(5), &wanted, |_| true, |_, _| Some(1.), &|| false);
        assert!(reached.contains_key(&poly(1)));
        assert!(reached.contains_key(&poly(3)));
        assert!(!reached.contains_key(&poly(0)));
        // Weak membership alone is not a directed path in reverse.
        assert!(graph.same_component(poly(1), poly(5)));
        assert!(
            !graph
                .reaching_goal(
                    poly(1),
                    &HashSet::from([poly(5)]),
                    |_| true,
                    |_, _| Some(1.),
                    &|| false
                )
                .contains_key(&poly(5))
        );
        let goal = Some(DetourPoint {
            x: 3.5,
            y: 0.,
            z: 2.5,
        });
        let closed = |tile: &DetourTile, range, complete, stopped: &dyn Fn() -> bool| {
            closed_goal_component(
                &graph,
                &[tile],
                poly(0),
                (goal, range),
                complete,
                &|_| true,
                stopped,
            )
        };
        assert_eq!(closed(&tile, 0.1, true, &|| false), Ok(()));
        assert_eq!(
            closed(&tile, 4., true, &|| false),
            Err("possible_arrival_range_overlap")
        );
        assert_eq!(
            closed(&tile, 0.1, false, &|| false),
            Err("incomplete_tile_window")
        );
        assert_eq!(closed(&tile, 0.1, true, &|| true), Err("topology_budget"));
        let mut boundary = tile.clone();
        boundary.polygons[0].neighbors[0] = EXTERNAL_LINK;
        assert_eq!(
            closed(&boundary, 0.1, true, &|| false),
            Err("open_or_unsupported_component")
        );
        let mut offmesh = tile.clone();
        offmesh.off_mesh_connections.push(OffMeshConnection {
            start: DetourPoint {
                x: 0.,
                y: 0.,
                z: 0.,
            },
            end: DetourPoint {
                x: 3.,
                y: 0.,
                z: 2.,
            },
            radius: 0.5,
            polygon: 0,
            bidirectional: true,
            side: 0,
            user_id: 0,
        });
        assert_eq!(
            closed(&offmesh, 0.1, true, &|| false),
            Err("off_mesh_transition_possible")
        );
        // Same XY on distinct floors is conservatively an overlapping arrival
        // region, not a disconnected negative based on stacked geometry.
        let stacked_goal = Some(DetourPoint {
            x: 0.5,
            y: 20.,
            z: 0.5,
        });
        assert_eq!(
            closed_goal_component(
                &graph,
                &[&tile],
                poly(0),
                (stacked_goal, 0.1),
                true,
                &|_| true,
                &|| false
            ),
            Err("possible_arrival_range_overlap")
        );
    }

    #[test]
    fn goal_topology_never_reuses_replaced_mmap_asset() {
        use wow_domain::Vec3;
        let root = FixtureDirectory::new();
        let nav = NavigationData::new(&root.0).unwrap();
        let point = [0.5, 0.5, 0.];
        let path = root.tile(point);
        let quad = [[0., 0., 0.], [3., 0., 0.], [3., 0., 3.], [0., 0., 3.]];
        fs::write(&path, flat_tile(&quad)).unwrap();
        let params = root.0.join("000.mmap");
        fs::write(&params, [0; 16]).unwrap(); // identity only for this injected graph
        let cached = nav.load_cached_tile(&path).unwrap();
        let tile = cached.parsed().unwrap();
        let graph =
            Arc::new(build_graph(std::slice::from_ref(&tile.tile), false, &|| false).unwrap());
        nav.graphs.lock().unwrap().push_back(CachedGraph {
            key: (
                0,
                false,
                vec![(
                    path.file_name().unwrap().to_str().unwrap().to_owned(),
                    cached.identity.0,
                    cached.identity.1,
                )],
            ),
            id: 1,
            graph,
            complete_window: true,
            params_identity: asset_identity(&params),
        });
        let goal = Vec3::new(0.5, 0.5, 0.);
        let opening = Vec3::new(1., 1., 0.);
        let initial = nav.goal_opening_topology(0, goal, 0.2, None, &[opening], &|| false);
        assert_eq!(
            initial[0].connection,
            GoalConnection::Connected,
            "{initial:?}"
        );
        let triangle = [[0., 0., 0.], [3., 0., 0.], [0., 0., 3.]];
        fs::write(&path, flat_tile(&triangle)).unwrap();
        let changed = nav.goal_opening_topology(0, goal, 0.2, None, &[opening], &|| false);
        assert_eq!(changed[0].connection, GoalConnection::Unknown);
        assert_eq!(changed[0].reason, "tile_asset_missing_or_changed");
        let wrong_map = nav.goal_opening_topology(1, goal, 0.2, None, &[opening], &|| false);
        assert_eq!(wrong_map[0].connection, GoalConnection::Unknown);
    }

    #[test]
    fn geometry_queries_reuse_tiles_and_discard_replaced_asset_evidence() {
        use super::super::surface::SurfaceProbe;

        let root = FixtureDirectory::new();
        let navigation = NavigationData::new(&root.0).unwrap();
        let point = [0.5, 0.5, 0.0];
        let path = root.tile(point);
        let triangle = [[0., 0., 0.], [3., 0., 0.], [0., 0., 3.]];
        let quad = [[0., 0., 0.], [3., 0., 0.], [3., 0., 3.], [0., 0., 3.]];
        fs::write(&path, flat_tile(&triangle)).unwrap();

        let mut batch = GeometryBatch::new(&navigation, 0);
        let old = Arc::clone(&batch.tile_at(point).unwrap().geometry);
        assert!(Arc::ptr_eq(
            &old,
            &batch.tile_at([1., 1., 0.]).unwrap().geometry
        ));
        let old_surface = navigation.route_surfaces(0, &[point])[0].unwrap();
        assert_eq!(
            navigation.height_on_route_surface(old_surface, point),
            Some(0.)
        );
        assert_eq!(
            navigation.cached_surface_samples(0, &[point])[0].height,
            Some(0.)
        );

        fs::write(&path, flat_tile(&quad)).unwrap();
        assert!(!batch.is_current());
        let mut fresh = GeometryBatch::new(&navigation, 0);
        assert!(!Arc::ptr_eq(&old, &fresh.tile_at(point).unwrap().geometry));
        assert_eq!(navigation.height_on_route_surface(old_surface, point), None);
        let new_surface = navigation.route_surfaces(0, &[point])[0].unwrap();
        assert_eq!(new_surface.identity, old_surface.identity);
        assert_eq!(
            navigation.height_on_route_surface(new_surface, point),
            Some(0.)
        );

        let probe = SurfaceProbe {
            point,
            raw_terrain_height: None,
            route_height: None,
            previous: None,
        };
        let observation = &navigation.surface_candidates(0, &[probe])[0];
        assert!(observation.available);
        assert!(!observation.world_geometry_verified);
        fs::write(&path, b"malformed").unwrap();
        assert!(!navigation.cached_surface_samples(0, &[point])[0].available);
        assert!(!navigation.surface_candidates(0, &[probe])[0].available);
        assert_eq!(navigation.height_on_route_surface(new_surface, point), None);
        fs::remove_file(path).unwrap();
        assert!(!navigation.cached_surface_samples(0, &[point])[0].available);
    }

    #[test]
    fn exhausted_surface_budget_does_not_load_a_tile() {
        let root = FixtureDirectory::new();
        let point = [0.5, 0.5, 0.];
        fs::write(
            root.tile(point),
            flat_tile(&[[0., 0., 0.], [3., 0., 0.], [0., 0., 3.]]),
        )
        .unwrap();
        let navigation = NavigationData::new(&root.0).unwrap();
        let (surfaces, complete) = navigation
            .route_surfaces_bounded_cancellable(0, &[point], Some(0), &|| false)
            .unwrap();
        assert!(!complete);
        assert_eq!(surfaces, vec![None]);
        assert!(
            lock_recover(&navigation.cache, "navigation.tile_cache")
                .entries
                .is_empty()
        );
    }

    #[test]
    fn failed_routes_do_not_poison_neighboring_endpoint_queries() {
        let start = DetourPoint::from_wow(1.0, 1.0, 1.0).unwrap();
        let first = DetourPoint::from_wow(2.1, 3.0, 4.0).unwrap();
        let second = DetourPoint::from_wow(2.2, 3.0, 4.0).unwrap();
        assert_ne!(
            NegativeRouteKey::new(7, start, first),
            NegativeRouteKey::new(7, start, second)
        );
        assert_ne!(
            NegativeRouteKey::new(7, start, first),
            NegativeRouteKey::new(7, second, first)
        );
        assert_ne!(
            NegativeRouteKey::new(7, start, first),
            NegativeRouteKey::new(8, start, first)
        );
    }

    #[test]
    fn repeated_disconnected_route_reuses_only_fresh_exact_failure_evidence() {
        // Exercise the existing cache directly: no terrain fixture, clock
        // sleeps, or live movement are needed to test evidence lifetime.
        let navigation = NavigationData::new(std::env::temp_dir()).unwrap();
        let start = DetourPoint::from_wow(1.0, 1.0, 1.0).unwrap();
        let blocked = DetourPoint::from_wow(2.1, 3.0, 4.0).unwrap();
        let nearby = DetourPoint::from_wow(2.2, 3.0, 4.0).unwrap();
        let exact = NegativeRouteKey::new(7, start, blocked);
        let different_endpoint = NegativeRouteKey::new(7, start, nearby);
        let different_floor_graph = NegativeRouteKey::new(8, start, blocked);

        navigation.record_negative_route(exact, NavigationError::Cancelled);
        assert_eq!(navigation.cached_negative_route(exact), None);

        let failure = NavigationError::Disconnected { explored: Some(5) };
        navigation.record_negative_route(exact, failure.clone());
        assert_eq!(navigation.cached_negative_route(exact), Some(failure));
        assert_eq!(navigation.cached_negative_route(different_endpoint), None);
        assert_eq!(
            navigation.cached_negative_route(different_floor_graph),
            None
        );

        assert_eq!(
            navigation.cached_negative_route(exact),
            Some(NavigationError::Disconnected { explored: Some(5) })
        );
        assert_eq!(
            navigation.cached_negative_route(NegativeRouteKey::new(9, start, blocked)),
            None
        );
    }
}
