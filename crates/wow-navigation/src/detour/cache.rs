//! Navigation cache responsibilities.

#[allow(unused_imports)]
use super::format::*;
#[allow(unused_imports)]
use super::graph::*;
#[allow(unused_imports)]
use super::route::*;
#[allow(unused_imports)]
use super::*;
use crate::terrain::{AssetIdentity, asset_identity};

use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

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
const NEGATIVE_ROUTE_TTL: Duration = Duration::from_secs(10);

#[derive(Debug)]
struct CachedGraph {
    key: GraphKey,
    id: u64,
    graph: std::sync::Arc<RouteGraph>,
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
    expires_at: Instant,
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
        use wow_domain::{Vec3, WorldPosition};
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
                let side = |poly: PolygonRef| -> Option<(WorldPosition, SurfaceIdentity)> {
                    let tile = tiles.get(poly.tile)?;
                    let polygon = tile.polygons.get(poly.polygon)?;
                    if !polygon.walkable(false)
                        || SurfaceKind::from_flags(polygon.flags) != SurfaceKind::Ground
                    {
                        return None;
                    }
                    let center_point = tile.polygon_center(poly.polygon).ok()?;
                    let dx = center_point.x - midpoint.x;
                    let dz = center_point.z - midpoint.z;
                    let len = dx.hypot(dz);
                    if len < 0.1 {
                        return None;
                    }
                    let fraction = (0.8 / len).min(0.8);
                    let projected = tile.closest_point_on_polygon(
                        poly.polygon,
                        DetourPoint {
                            x: midpoint.x + dx * fraction,
                            y: midpoint.y + (center_point.y - midpoint.y) * fraction,
                            z: midpoint.z + dz * fraction,
                        },
                    )?;
                    let (x, y, z) = projected.to_wow();
                    if (x - point.x).abs() > radius || (y - point.y).abs() > radius {
                        return None;
                    }
                    Some((
                        WorldPosition {
                            map: center.map,
                            point: Vec3::new(x, y, z),
                            orientation: 0.,
                        },
                        SurfaceIdentity {
                            map_id: center.map,
                            tile: [tile.header.x, tile.header.y, tile.header.layer],
                            polygon: poly.polygon,
                        },
                    ))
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
        if points.is_empty() || points.len() > super::vision::MAX_LOCAL_VISION_POINTS {
            return None;
        }
        let started_at = Instant::now();
        Some(super::vision::LocalGeometrySample::new(
            started_at,
            self.cached_surface_samples(map_id, points),
        ))
    }

    /// Sample route-local tiles. Missing or malformed tiles are unknown, not
    /// obstacles. Tile identities are checked against disk and refreshed when
    /// needed; this does not perform a route search.
    pub fn cached_surface_samples(
        &self,
        map_id: u32,
        points: &[[f32; 3]],
    ) -> Vec<LocalSurfaceSample> {
        let mut batch = GeometryBatch::new(self, map_id);
        let samples = points
            .iter()
            .map(|point| {
                let tile = batch.tile_at(*point).map(|tile| &tile.geometry);
                let probe = DetourPoint::from_wow(point[0], point[1], point[2]);
                match (tile, probe) {
                    (Some(tile), Ok(probe)) => {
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
                        LocalSurfaceSample {
                            available: true,
                            height: nearest.as_ref().map(|nearest| nearest.point.to_wow().2),
                            tile: Some([tile.header.x, tile.header.y, tile.header.layer]),
                            polygon: nearest.map(|nearest| nearest.polygon),
                        }
                    }
                    _ => LocalSurfaceSample::unavailable(),
                }
            })
            .collect();
        if batch.is_current() {
            samples
        } else {
            vec![LocalSurfaceSample::unavailable(); points.len()]
        }
    }

    /// Attach the exact navmesh floor to accepted route points. Route points
    /// were projected onto these tiles during path construction, so Z is used
    /// to disambiguate bridges, basements, and stacked interiors. A route tile
    /// that was evicted from the small hot cache is loaded again explicitly.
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
    /// validated route indefinitely. When `soft_budget` expires, the remaining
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
        soft_budget: Option<Duration>,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(Vec<Option<super::surface::RouteSurface>>, bool)> {
        if is_cancelled() {
            return Err(super::NavigationError::Cancelled.into());
        }
        let started = Instant::now();
        let mut batch = GeometryBatch::new(self, map_id);
        let mut surfaces = Vec::with_capacity(points.len());
        let mut previous = None::<super::surface::RouteSurface>;
        let mut complete = true;

        for point in points {
            if is_cancelled() {
                return Err(super::NavigationError::Cancelled.into());
            }
            if soft_budget.is_some_and(|budget| started.elapsed() >= budget) {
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
            if soft_budget.is_some_and(|budget| started.elapsed() >= budget) {
                complete = false;
                break;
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

    /// Observe alternative surfaces and load the endpoint tile when needed.
    /// Ranking is advisory; route connectivity and independent collision must
    /// still authorize any correction before movement uses it.
    pub fn surface_candidates(
        &self,
        map_id: u32,
        probes: &[super::surface::SurfaceProbe],
    ) -> Vec<super::surface::SurfaceObservation> {
        let mut batch = GeometryBatch::new(self, map_id);
        let observations = probes
            .iter()
            .map(|probe| {
                let tile = batch.tile_at(probe.point).map(|tile| &tile.geometry);
                super::surface::observe_indexed_surface(map_id, tile, probe)
            })
            .collect();
        if batch.is_current() {
            observations
        } else {
            probes
                .iter()
                .map(|probe| super::surface::observe_indexed_surface(map_id, None, probe))
                .collect()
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
        let key = (map_id, allow_water, loaded_tile_identity);
        let cached = {
            let mut graphs = lock_recover(&self.graphs, "navigation graphs");
            graphs
                .iter()
                .position(|known| known.key == key)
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
        let result = route_loaded_tiles_with_graph(
            &tiles,
            start,
            end_probe,
            allow_water,
            search_node_budget,
            &self.tuning,
            cancelled,
            Some(graph.as_ref()),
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
            .map(|points| points.into_iter().map(DetourPoint::to_wow_array).collect())
    }

    fn cached_negative_route(&self, key: NegativeRouteKey) -> Option<NavigationError> {
        let now = Instant::now();
        let mut failures = lock_recover(&self.negative_routes, "navigation negative routes");
        failures.retain(|failure| failure.expires_at > now);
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
        let now = Instant::now();
        let mut failures = lock_recover(&self.negative_routes, "navigation negative routes");
        failures.retain(|failure| failure.expires_at > now && failure.key != key);
        failures.push_back(NegativeRouteFailure {
            key,
            expires_at: now + NEGATIVE_ROUTE_TTL,
            error,
        });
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
            let path = std::env::temp_dir().join(format!(
                "wow-geometry-batch-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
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
        let mut payload = Vec::new();
        for value in [
            DETOUR_NAVMESH_MAGIC,
            DETOUR_VERSION,
            0,
            0,
            0,
            0,
            1,
            vertices.len() as u32,
            0,
            1,
            0,
            0,
            0,
            0,
            1,
        ] {
            payload.extend(value.to_le_bytes());
        }
        for value in [2.0_f32, 0.5, 1.0, 0.0, 0.0, 0.0, 3.0, 0.0, 3.0, 1.0] {
            payload.extend(value.to_le_bytes());
        }
        for vertex in vertices {
            for value in vertex {
                payload.extend(value.to_le_bytes());
            }
        }
        payload.extend(0_u32.to_le_bytes());
        for index in 0..VERTICES_PER_POLYGON {
            let vertex = if index < vertices.len() {
                index as u16
            } else {
                0
            };
            payload.extend(vertex.to_le_bytes());
        }
        payload.extend([0; VERTICES_PER_POLYGON * 2]);
        payload.extend(NAV_GROUND.to_le_bytes());
        payload.extend([vertices.len() as u8, 0]);
        payload.extend([0; 12]); // Empty detail mesh.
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
            .route_surfaces_bounded_cancellable(0, &[point], Some(Duration::ZERO), &|| false)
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

        lock_recover(&navigation.negative_routes, "navigation negative routes")
            .front_mut()
            .unwrap()
            .expires_at = Instant::now();
        assert_eq!(navigation.cached_negative_route(exact), None);
        assert!(lock_recover(&navigation.negative_routes, "navigation negative routes").is_empty());
    }
}
