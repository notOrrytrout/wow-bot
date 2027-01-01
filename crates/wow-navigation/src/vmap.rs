#[derive(Clone, Debug, Default)]
pub struct VmapSource {
    pub root: String,
}

use crate::detour::{PacketReader, triangle_height_xz};
use crate::terrain::{AssetIdentity, asset_identity, grid_coordinate};
use anyhow::{Result, ensure};
use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
};
use wow_domain::Vec3;

// AzerothCore VMAP 4.8 uses mirrored map coordinates and ZYX model
// rotations (yaw = rot.y, pitch = rot.x, roll = rot.z).
type Point = [f64; 3];
type Triangle = [[f32; 3]; 3];
const ORIGIN: f32 = 32.0 * crate::terrain::GRID_SIZE;
pub(crate) const FLOOR_MATCH_YARDS: f32 = 1.5;
const CONTACT_EPSILON: f64 = 0.06;
const SUPPORT_MATCH_YARDS: f64 = 0.20;
pub(super) const MAX_TILE_BYTES: u64 = 8 * 1024 * 1024;
pub(super) const MAX_MODEL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PLACEMENTS: usize = 50_000;
const MAX_CACHED_FACES: usize = 1_000_000;
const MAX_MODEL_FACES: usize = MAX_CACHED_FACES;
const MAX_QUERY_FACES: usize = 300_000;
const MAX_QUERY_PLACEMENTS: usize = 256;
// Every sweep or support proof shares a deterministic geometry work limit.
// Incomplete geometry never authorizes a clear step.
#[derive(Default)]
struct QueryWork {
    faces: usize,
    placements: usize,
}
impl QueryWork {
    fn take_face(&mut self) -> bool {
        self.faces += 1;
        self.faces <= MAX_QUERY_FACES
    }
    fn take_placement(&mut self) -> bool {
        self.placements += 1;
        self.placements <= MAX_QUERY_PLACEMENTS
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaticClearance {
    Clear,
    Separating,
    Blocked,
    Unknown,
}

/// Dimensions and grade from the loaded MMAP's baked ground agent, not combat
/// reach or a guessed character radius.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GroundAgent {
    pub radius: f32,
    pub height: f32,
    pub slope_degrees: f32,
    pub climb: f32,
}

impl GroundAgent {
    pub(crate) fn from_header(header: &crate::detour::DetourTileHeader) -> Option<Self> {
        let agent = Self {
            radius: header.walkable_radius,
            height: header.walkable_height,
            slope_degrees: header.walkable_slope_angle,
            climb: header.walkable_climb,
        };
        agent.valid().then_some(agent)
    }

    /// Conservative profile across a route/tile seam.
    pub(crate) fn merge(self, next: Self) -> Self {
        Self {
            radius: self.radius.max(next.radius),
            height: self.height.max(next.height),
            slope_degrees: self.slope_degrees.min(next.slope_degrees),
            climb: self.climb.min(next.climb),
        }
    }

    pub(crate) fn valid(self) -> bool {
        self.radius.is_finite()
            && self.height.is_finite()
            && self.slope_degrees.is_finite()
            && self.climb.is_finite()
            && self.radius > 0.
            && self.radius <= 4.
            && self.height > 2. * self.radius
            && self.height <= 8.
            && (0. ..90.).contains(&self.slope_degrees)
            && self.climb >= 0.
    }

    // A low stair riser can be discontinuous, unlike a normal ramp. Do not
    // interpret the (often much larger) baked climb limit as permission for
    // an arbitrary near-vertical movement step.
    pub(crate) fn low_riser(self) -> f32 {
        self.climb.min(0.35)
    }

    pub(crate) fn supports_grade(self, from: Vec3, to: Vec3) -> bool {
        let run = (to.x - from.x).hypot(to.y - from.y);
        let rise = (to.z - from.z).abs();
        self.valid()
            && run > 0.001
            && rise <= (run * self.slope_degrees.to_radians().tan() + 0.03).max(self.low_riser())
    }
}

#[derive(Clone, Copy, Debug)]
struct Bounds {
    low: Point,
    high: Point,
}

impl Bounds {
    fn new(low: Point, high: Point) -> Option<Self> {
        (0..3)
            .all(|i| low[i].is_finite() && high[i].is_finite() && low[i] <= high[i])
            .then_some(Self { low, high })
    }

    fn from_points(points: impl IntoIterator<Item = Point>) -> Option<Self> {
        let mut low = [f64::INFINITY; 3];
        let mut high = [f64::NEG_INFINITY; 3];
        for p in points {
            if !p.iter().all(|v| v.is_finite()) {
                return None;
            }
            for i in 0..3 {
                low[i] = low[i].min(p[i]);
                high[i] = high[i].max(p[i]);
            }
        }
        Self::new(low, high)
    }

    fn overlaps(self, other: Self) -> bool {
        (0..3).all(|i| self.low[i] <= other.high[i] && self.high[i] >= other.low[i])
    }

    fn corners(self) -> impl Iterator<Item = Point> {
        (0..8).map(move |bits| {
            std::array::from_fn(|i| {
                if bits & (1 << i) == 0 {
                    self.low[i]
                } else {
                    self.high[i]
                }
            })
        })
    }
}

#[derive(Clone, Debug)]
struct Placement {
    path: Option<PathBuf>,
    world_bounds: Option<Bounds>,
    origin: Point,
    rotation: [Point; 3],
    scale: f64,
    wmo: bool,
    area_candidate: bool,
    adt_id: i32,
}

impl Placement {
    fn world(&self, p: Point) -> Point {
        let p = p.map(|v| v * self.scale);
        let [x, y, z] = self.rotation.map(|row| dot(row, p));
        [
            f64::from(ORIGIN) - self.origin[0] - x,
            f64::from(ORIGIN) - self.origin[1] - y,
            self.origin[2] + z,
        ]
    }

    fn local(&self, p: Point) -> Point {
        let p = [
            f64::from(ORIGIN) - self.origin[0] - p[0],
            f64::from(ORIGIN) - self.origin[1] - p[1],
            p[2] - self.origin[2],
        ];
        std::array::from_fn(|i| {
            (0..3).map(|j| self.rotation[j][i] * p[j]).sum::<f64>() / self.scale
        })
    }

    fn local_bounds(&self, world: Bounds) -> Option<Bounds> {
        Bounds::from_points(world.corners().map(|p| self.local(p)))
    }
}

fn rotation_zyx(rot: [f32; 3]) -> [Point; 3] {
    let (sin_yaw, cos_yaw) = f64::from(rot[1]).to_radians().sin_cos();
    let (sin_pitch, cos_pitch) = f64::from(rot[0]).to_radians().sin_cos();
    let (sin_roll, cos_roll) = f64::from(rot[2]).to_radians().sin_cos();
    [
        [
            cos_yaw * cos_pitch,
            cos_yaw * sin_pitch * sin_roll - sin_yaw * cos_roll,
            cos_yaw * sin_pitch * cos_roll + sin_yaw * sin_roll,
        ],
        [
            sin_yaw * cos_pitch,
            sin_yaw * sin_pitch * sin_roll + cos_yaw * cos_roll,
            sin_yaw * sin_pitch * cos_roll - cos_yaw * sin_roll,
        ],
        [-sin_pitch, cos_pitch * sin_roll, cos_pitch * cos_roll],
    ]
}

struct ModelFace {
    points: [Point; 3],
    bounds: Bounds,
}

struct ModelGroup {
    flags: u32,
    group_id: i32,
    bounds: Bounds,
    faces: Vec<ModelFace>,
}

struct CollisionModel {
    root_id: i32,
    groups: Vec<ModelGroup>,
    face_count: usize,
}

impl CollisionModel {
    // Retain the VMAP's existing group structure. Group bounds are derived
    // from the actual validated triangle vertices, not trusted header bounds.
    // The exact query budget counts only faces in intersecting groups.
    fn faces_in(&self, bounds: Bounds) -> impl Iterator<Item = &ModelFace> {
        self.group_faces_in(bounds).map(|(_, face)| face)
    }
    fn group_faces_in(&self, bounds: Bounds) -> impl Iterator<Item = (&ModelGroup, &ModelFace)> {
        self.groups
            .iter()
            .filter(move |group| group.bounds.overlaps(bounds))
            .flat_map(|group| group.faces.iter().map(move |face| (group, face)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct WmoArea {
    pub root_id: i32,
    pub adt_id: i32,
    pub group_id: i32,
    pub flags: u32,
}

/// Exact parsed WMO placement, not a guessed building or doorway label.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(crate) struct WmoPlacementIdentity {
    pub root_id: i32,
    pub adt_id: i32,
    pub model: String,
    pub origin: [u64; 3],
    pub rotation: [[u64; 3]; 3],
    pub scale: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct WmoEntranceSeam {
    pub boundary: [Vec3; 2],
    pub sides: [Vec3; 2],
    pub areas: [WmoArea; 2],
    pub placement: WmoPlacementIdentity,
}
pub(crate) struct AreaFloorProbe {
    pub contact: Option<(f32, WmoArea)>,
    pub placement: Option<WmoPlacementIdentity>,
    pub assets: Vec<(PathBuf, AssetIdentity)>,
}

struct FloorProbe {
    best: Option<FloorContact>,
    complete: bool,
    ambiguous: bool,
    assets: Vec<(PathBuf, AssetIdentity)>,
}

#[derive(Clone)]
struct FloorContact {
    area: WmoArea,
    position: Vec3,
    triangle: [Point; 3],
    tile: PathBuf,
    tile_identity: AssetIdentity,
    model: PathBuf,
    model_identity: AssetIdentity,
    placement_origin: Point,
    rotation: [Point; 3],
    scale: f64,
}

impl FloorContact {
    fn current(&self) -> bool {
        asset_identity(&self.tile) == Some(self.tile_identity)
            && asset_identity(&self.model) == Some(self.model_identity)
    }

    fn same_placement(&self, other: &Self) -> bool {
        self.model == other.model
            && self.model_identity == other.model_identity
            && self.placement_origin == other.placement_origin
            && self.rotation == other.rotation
            && self.scale == other.scale
    }

    fn matches_placement(
        &self,
        placement: &Placement,
        tile: &Path,
        model_identity: Option<AssetIdentity>,
    ) -> bool {
        placement.wmo
            && placement.path.as_deref() == Some(self.model.as_path())
            && model_identity == Some(self.model_identity)
            && tile == self.tile
            && placement.origin == self.placement_origin
            && placement.rotation == self.rotation
            && placement.scale == self.scale
    }
}

/// A verified low descent or a landing on a rising WMO face. A landing
/// requires the same triangle beneath both endpoints of the step.
struct FloorTransition {
    ascent: bool,
    contacts: Vec<FloorContact>,
    to: Vec3,
}

fn shares_edge(a: &[Point; 3], b: &[Point; 3]) -> bool {
    a.iter().filter(|vertex| b.contains(vertex)).count() >= 2
}

impl FloorTransition {
    fn current(&self) -> bool {
        self.contacts.iter().all(FloorContact::current)
    }

    fn supports(
        &self,
        triangle: [Point; 3],
        placement: &Placement,
        tile: &Path,
        model_identity: Option<AssetIdentity>,
        agent: GroundAgent,
    ) -> bool {
        if !walkable_face(triangle, agent) {
            return false;
        }
        // A face covering the lower endpoint above its confirmed support
        // is a possible upper floor/ceiling, never departure contact.
        if floor_height_at(triangle, self.to)
            .is_some_and(|height| height > self.to.z + CONTACT_EPSILON as f32)
        {
            return false;
        }
        let Some(first) = self.contacts.first() else {
            return false;
        };
        if self.ascent {
            // Only the landing itself and a low walkable continuation
            // sharing its edge on the same placement can touch the feet.
            return first.matches_placement(placement, tile, model_identity)
                && (triangle == first.triangle
                    || (shares_edge(&triangle, &first.triangle)
                        && triangle
                            .iter()
                            .all(|v| v[2] <= f64::from(self.to.z + agent.low_riser()))
                        && floor_height_at(triangle, self.to).is_none()));
        }
        let from = first.position;
        let Some(start_plane) = plane_height(triangle, as_point(from)) else {
            return false;
        };
        let Some(end_plane) = plane_height(triangle, as_point(self.to)) else {
            return false;
        };
        if (start_plane - f64::from(from.z)).abs() > SUPPORT_MATCH_YARDS
            || end_plane > f64::from(from.z) + CONTACT_EPSILON
            || end_plane < f64::from(self.to.z) - SUPPORT_MATCH_YARDS
        {
            return false;
        }
        self.contacts.iter().any(|support| {
            // Only the upper support the foot actually occupied, or a
            // directly edge-connected walkable face on that same instance.
            support.position.z > self.to.z + CONTACT_EPSILON as f32
                && support.matches_placement(placement, tile, model_identity)
                && (triangle == support.triangle
                    || (shares_edge(&triangle, &support.triangle)
                        && plane_height(triangle, as_point(support.position)).is_some_and(|h| {
                            (h - f64::from(support.position.z)).abs() <= SUPPORT_MATCH_YARDS
                        })))
        })
    }
}

type TileEntry = (AssetIdentity, Arc<Vec<Placement>>);
type ModelEntry = (Option<AssetIdentity>, Option<Arc<CollisionModel>>);

/// Shared bounded cache for supporting WMO floors and static collision.
/// Tile placements are parsed once. Raw model geometry is shared between
/// placements and queries; only nearby triangles need a world transform.
#[derive(Default)]
pub(crate) struct FloorCache {
    tiled_maps: BTreeMap<PathBuf, (AssetIdentity, bool)>,
    tiles: BTreeMap<PathBuf, TileEntry>,
    tile_order: VecDeque<PathBuf>,
    models: BTreeMap<PathBuf, ModelEntry>,
    model_order: VecDeque<PathBuf>,
    cached_faces: usize,
    // Explicit catalog and scoped advisory queries enable asset recording.
    catalog_assets: Option<BTreeMap<PathBuf, AssetIdentity>>,
}

impl FloorCache {
    pub(crate) fn begin_catalog_assets(&mut self) {
        self.catalog_assets = Some(BTreeMap::new());
    }
    pub(crate) fn finish_catalog_assets(&mut self) -> BTreeMap<PathBuf, AssetIdentity> {
        self.catalog_assets.take().unwrap_or_default()
    }
    /// Collect the actual assets used by one bounded advisory query, without
    /// holding the cache lock across cells or disrupting a catalog survey.
    pub(crate) fn with_asset_evidence<T>(
        &mut self,
        query: impl FnOnce(&mut Self) -> T,
    ) -> (T, BTreeMap<PathBuf, AssetIdentity>) {
        let prior = self.catalog_assets.take();
        self.begin_catalog_assets();
        let value = query(self);
        let used = self.finish_catalog_assets();
        self.catalog_assets = prior;
        if let Some(assets) = self.catalog_assets.as_mut() {
            for (path, identity) in &used {
                assets.entry(path.clone()).or_insert(*identity);
            }
        }
        (value, used)
    }

    fn record_catalog_asset(&mut self, path: &Path, identity: AssetIdentity) {
        if let Some(assets) = self.catalog_assets.as_mut() {
            assets.entry(path.to_owned()).or_insert(identity);
        }
    }

    /// Explicit offline selected-placement survey. Find an exact shared
    /// triangle boundary carrying opposing existing WMO group semantics.
    /// Neither a seam nor its span is physical doorway clearance.
    pub(crate) fn entrance_seams(
        &mut self,
        root: &Path,
        map: u32,
        grid: [u32; 2],
        model_name: &str,
        tables: &crate::environment::EnvironmentTables,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Vec<WmoEntranceSeam> {
        use crate::environment::LocalEnvironment;
        let Some(_) = self.tiled_map(root, map) else {
            return Vec::new();
        };
        if grid.iter().any(|&v| v >= 64) {
            return Vec::new();
        }
        let [x, y] = grid;
        let path = root.join(format!("{map:03}_{y:02}_{x:02}.vmtile"));
        let Some(placements) = self.tile(&path) else {
            return Vec::new();
        };
        let mut result = Vec::new();
        for placement in placements.iter().filter(|placement| {
            placement.wmo
                && placement
                    .path
                    .as_ref()
                    .and_then(|path| path.file_name())
                    .and_then(|name| name.to_str())
                    == Some(model_name)
        }) {
            if cancelled() {
                break;
            }
            let Some(path) = placement.path.as_ref() else {
                continue;
            };
            let (_, Some(model)) = self.model(path) else {
                continue;
            };
            let identity = WmoPlacementIdentity {
                root_id: model.root_id,
                adt_id: placement.adt_id,
                model: model_name.to_owned(),
                origin: placement.origin.map(f64::to_bits),
                rotation: placement.rotation.map(|row| row.map(f64::to_bits)),
                scale: placement.scale.to_bits(),
            };
            type EdgeKey = ([i64; 3], [i64; 3]);
            #[derive(Clone, Copy)]
            struct SideFace {
                area: WmoArea,
                edge: [Point; 2],
                other: Point,
                label: LocalEnvironment,
            }
            let mut shared = BTreeMap::<EdgeKey, Vec<SideFace>>::new();
            for group in &model.groups {
                let area = WmoArea {
                    root_id: model.root_id,
                    adt_id: placement.adt_id,
                    group_id: group.group_id,
                    flags: group.flags,
                };
                let label = tables.wmo(area);
                for face in &group.faces {
                    if cancelled() {
                        return result;
                    }
                    let [a, b, c] = face.points.map(|point| placement.world(point));
                    // Broad floor-like discovery only; each actual accepted
                    // leg later checks the specific baked agent grade.
                    let normal = cross(sub(b, a), sub(c, a));
                    let length = norm2(normal).sqrt();
                    if length <= 1e-9 || normal[2].abs() / length < 0.5 {
                        continue;
                    }
                    for (u, v, w) in [(a, b, c), (b, c, a), (c, a, b)] {
                        if norm2(sub(u, v)).sqrt() < 0.35 {
                            continue;
                        }
                        let key = |p: Point| p.map(|v| (v * 100.).round() as i64);
                        let (u_key, v_key) = (key(u), key(v));
                        let edge_key = if u_key <= v_key {
                            (u_key, v_key)
                        } else {
                            (v_key, u_key)
                        };
                        shared.entry(edge_key).or_default().push(SideFace {
                            area,
                            edge: [u, v],
                            other: w,
                            label,
                        });
                    }
                }
            }
            let vec = |p: Point| Vec3::new(p[0] as f32, p[1] as f32, p[2] as f32);
            for faces in shared.values() {
                if cancelled() || result.len() >= 4096 {
                    return result;
                }
                let Some(outside) = faces
                    .iter()
                    .find(|face| face.label == LocalEnvironment::Outdoor)
                else {
                    continue;
                };
                let Some(inside) = faces
                    .iter()
                    .find(|face| face.label == LocalEnvironment::Indoor)
                else {
                    continue;
                };
                let [u, v] = outside.edge;
                let [r, s] = inside.edge;
                let close = |a, b| norm2(sub(a, b)).sqrt() < 0.02;
                if !(close(u, r) && close(v, s) || close(u, s) && close(v, r)) {
                    continue;
                }
                let midpoint: Point = std::array::from_fn(|i| (u[i] + v[i]) * 0.5);
                let side = |face: &SideFace| {
                    let run = (face.other[0] - midpoint[0]).hypot(face.other[1] - midpoint[1]);
                    if run < 0.0001 {
                        return None;
                    }
                    let f = (0.8 / run).min(0.8);
                    Some(vec(std::array::from_fn(|i| {
                        midpoint[i] + f * (face.other[i] - midpoint[i])
                    })))
                };
                let Some((a, b)) = side(outside).zip(side(inside)) else {
                    continue;
                };
                if a.distance(b) < 0.1 {
                    continue;
                }
                result.push(WmoEntranceSeam {
                    boundary: [vec(u), vec(v)],
                    sides: [a, b],
                    areas: [outside.area, inside.area],
                    placement: identity.clone(),
                });
            }
        }
        result
    }

    // Global/non-tiled map models are not covered by the tile placement
    // reader. Do not interpret a tile list as complete static coverage on
    // such a map. The server stores the tiled flag immediately after magic.
    fn tiled_map(&mut self, root: &Path, map: u32) -> Option<(PathBuf, AssetIdentity)> {
        let path = root.join(format!("{map:03}.vmtree"));
        let identity = asset_identity(&path)?;
        self.record_catalog_asset(&path, identity);
        let tiled = if let Some((_, tiled)) = self
            .tiled_maps
            .get(&path)
            .filter(|(known, _)| *known == identity)
        {
            *tiled
        } else {
            let mut header = [0; 13];
            fs::File::open(&path).ok()?.read_exact(&mut header).ok()?;
            if !identity.1.matches_bytes(&header) {
                return None;
            }
            let tiled = &header[..8] == b"VMAP_4.8" && header[8] == 1 && &header[9..] == b"NODE";
            if asset_identity(&path) != Some(identity) {
                return None;
            }
            self.tiled_maps.insert(path.clone(), (identity, tiled));
            while self.tiled_maps.len() > 8 {
                self.tiled_maps.pop_first();
            }
            tiled
        };
        tiled.then_some((path, identity))
    }

    fn tile(&mut self, path: &Path) -> Option<Arc<Vec<Placement>>> {
        let identity = asset_identity(path)?;
        self.record_catalog_asset(path, identity);
        if let Some((_, placements)) = self.tiles.get(path).filter(|(known, _)| *known == identity)
        {
            touch(&mut self.tile_order, path);
            return Some(Arc::clone(placements));
        }
        if identity.0 > MAX_TILE_BYTES {
            return None;
        }
        let bytes = fs::read(path).ok()?;
        if !identity.1.matches_bytes(&bytes) {
            return None;
        }
        let placements = Arc::new(placements(path.parent()?, &bytes).ok()?);
        if asset_identity(path) != Some(identity) {
            return None;
        }
        self.tiles
            .insert(path.to_owned(), (identity, Arc::clone(&placements)));
        touch(&mut self.tile_order, path);
        while self.tile_order.len() > 8 {
            self.tiles.remove(&self.tile_order.pop_front()?);
        }
        Some(placements)
    }

    fn model(&mut self, path: &Path) -> ModelEntry {
        let identity = asset_identity(path);
        if let Some(identity) = identity {
            self.record_catalog_asset(path, identity);
        }
        if let Some(entry) = self.models.get(path).filter(|entry| entry.0 == identity) {
            touch(&mut self.model_order, path);
            return entry.clone();
        }
        let model = (|| {
            if identity?.0 > MAX_MODEL_BYTES {
                return None;
            }
            let bytes = fs::read(path).ok()?;
            if !identity?.1.matches_bytes(&bytes) {
                return None;
            }
            let model = model_faces(&bytes).ok()?;
            if asset_identity(path) != identity || model.face_count == 0 {
                return None;
            }
            Some(Arc::new(model))
        })();
        // If the file changed while reading it, do not cache a negative
        // result using the new file's identity.
        if asset_identity(path) != identity {
            return (identity, None);
        }
        if let Some((_, Some(old))) = self.models.remove(path) {
            self.cached_faces -= old.face_count;
        }
        self.cached_faces += model.as_ref().map_or(0, |m| m.face_count);
        let result = (identity, model);
        self.models.insert(path.to_owned(), result.clone());
        touch(&mut self.model_order, path);
        while self.model_order.len() > 128 || self.cached_faces > MAX_CACHED_FACES {
            let Some(old) = self.model_order.pop_front() else {
                break;
            };
            if let Some((_, Some(model))) = self.models.remove(&old) {
                self.cached_faces -= model.face_count;
            }
        }
        result
    }

    pub fn height(&mut self, root: &Path, map: u32, point: Vec3) -> Option<f32> {
        self.floor_contact(root, map, point, None, &mut QueryWork::default())
            .map(|contact| contact.position.z)
    }

    pub(crate) fn support_height(
        &mut self,
        root: &Path,
        map: u32,
        point: Vec3,
        agent: GroundAgent,
    ) -> Option<f32> {
        self.floor_contact(root, map, point, Some(agent), &mut QueryWork::default())
            .map(|contact| contact.position.z)
    }

    /// Independently witnessed walkable WMO contact, with complete and unambiguous
    /// floor coverage. This is support evidence, never body clearance.
    pub(crate) fn verified_support_height(
        &mut self,
        root: &Path,
        map: u32,
        point: Vec3,
        agent: GroundAgent,
    ) -> Option<f32> {
        self.complete_support_sample(root, map, point, agent)
            .flatten()
    }

    /// A complete search can find no model floor; incomplete or ambiguous
    /// coverage is not evidence that terrain is the supporting surface.
    pub(crate) fn verified_support_sample(
        &mut self,
        root: &Path,
        map: u32,
        point: Vec3,
        agent: GroundAgent,
    ) -> Option<Option<f32>> {
        self.tiled_map(root, map)?;
        self.complete_support_sample(root, map, point, agent)
    }

    fn complete_support_sample(
        &mut self,
        root: &Path,
        map: u32,
        point: Vec3,
        agent: GroundAgent,
    ) -> Option<Option<f32>> {
        let result = self.floor_probe(
            root,
            map,
            point,
            Some(agent),
            &mut QueryWork::default(),
            true,
        )?;
        if !result.complete || result.ambiguous {
            return None;
        }
        match result.best {
            Some(contact) => contact.current().then_some(Some(contact.position.z)),
            None => Some(None),
        }
    }

    /// A lower contact on the same line may clear the foot of a ramp and
    /// still lie within its support plane tolerance. This nominates a split
    /// only. The caller must check both sweeps with the actual quantized feet.
    pub(crate) fn low_ramp_approach(
        &mut self,
        root: &Path,
        map: u32,
        from: Vec3,
        to: Vec3,
        agent: GroundAgent,
    ) -> Option<Vec3> {
        let rise = to.z - from.z;
        if rise <= CONTACT_EPSILON as f32
            || rise > agent.low_riser()
            || !agent.supports_grade(from, to)
        {
            return None;
        }
        let mut work = QueryWork::default();
        let mut support = |point| {
            let sample = self.floor_probe(root, map, point, Some(agent), &mut work, true)?;
            let face = sample.best?;
            (sample.complete
                && !sample.ambiguous
                && face.current()
                && Self::contact_matches_pose(face.position.z, point))
            .then_some(face)
        };
        let low = support(from)?;
        let high = support(to)?;
        if !low.same_placement(&high) || low.triangle == high.triangle {
            return None;
        }
        // At a plane of unit normal n, vertical separation d projects
        // to |n.z| * d. Leave the complete lower capsule radius clear.
        let [a, b, c] = high.triangle;
        let normal = cross(sub(b, a), sub(c, a));
        let radius = f64::from(agent.radius);
        let gap = radius * norm2(normal).sqrt() / normal[2].abs() - (radius + CONTACT_EPSILON);
        if !gap.is_finite() || gap >= SUPPORT_MATCH_YARDS {
            return None;
        }
        let desired = (gap.max(0.) + SUPPORT_MATCH_YARDS) * 0.5;
        let separation = |p| Some(plane_height(low.triangle, p)? - plane_height(high.triangle, p)?);
        let start = separation(as_point(from))?;
        let end = separation(as_point(to))?;
        if start <= SUPPORT_MATCH_YARDS || end >= 0. {
            return None;
        }
        let t = (start - desired) / (start - end);
        let at = |x: f32, y: f32| (f64::from(x) + t * (f64::from(y) - f64::from(x))) as f32;
        let mid = Vec3::new(at(from.x, to.x), at(from.y, to.y), from.z);
        let contact = support(mid)?;
        (contact.same_placement(&low)
            && contact.triangle == low.triangle
            && contact.position != from
            && contact.position != to)
            .then_some(contact.position)
    }

    pub(crate) fn contact_matches_pose(height: f32, pose: Vec3) -> bool {
        (height - pose.z).abs() <= CONTACT_EPSILON as f32
    }

    fn floor_contact(
        &mut self,
        root: &Path,
        map: u32,
        point: Vec3,
        agent: Option<GroundAgent>,
        work: &mut QueryWork,
    ) -> Option<FloorContact> {
        self.floor_probe(root, map, point, agent, work, false)?.best
    }

    pub(crate) fn area_floor(
        &mut self,
        root: &Path,
        map: u32,
        point: Vec3,
    ) -> Option<AreaFloorProbe> {
        let (tree, identity) = self.tiled_map(root, map)?;
        let result = self.floor_probe(root, map, point, None, &mut QueryWork::default(), true)?;
        if !result.complete || result.ambiguous || asset_identity(&tree) != Some(identity) {
            return None;
        }
        let mut assets = result.assets;
        assets.push((tree, identity));
        let placement = result.best.as_ref().and_then(|floor| {
            Some(WmoPlacementIdentity {
                root_id: floor.area.root_id,
                adt_id: floor.area.adt_id,
                model: floor.model.file_name()?.to_str()?.to_owned(),
                origin: floor.placement_origin.map(f64::to_bits),
                rotation: floor.rotation.map(|row| row.map(f64::to_bits)),
                scale: floor.scale.to_bits(),
            })
        });
        Some(AreaFloorProbe {
            contact: result.best.map(|floor| (floor.position.z, floor.area)),
            placement,
            assets,
        })
    }

    fn floor_probe(
        &mut self,
        root: &Path,
        map: u32,
        point: Vec3,
        agent: Option<GroundAgent>,
        work: &mut QueryWork,
        strict_area: bool,
    ) -> Option<FloorProbe> {
        let x = grid_coordinate(point.x).ok()? as u32;
        let y = grid_coordinate(point.y).ok()? as u32;
        let tile_path = root.join(format!("{map:03}_{y:02}_{x:02}.vmtile"));
        let placements = self.tile(&tile_path)?;
        let tile_identity = self.tiles.get(&tile_path)?.0;
        let center = as_point(point);
        let bounds = Bounds::new(
            [
                center[0],
                center[1],
                center[2] - f64::from(FLOOR_MATCH_YARDS),
            ],
            [
                center[0],
                center[1],
                center[2] + f64::from(FLOOR_MATCH_YARDS),
            ],
        )?;
        let mut best = None::<FloorContact>;
        let mut used = BTreeMap::new();
        let mut complete = true;
        let mut ambiguous = false;
        for placement in placements
            .iter()
            .filter(|p| if strict_area { p.area_candidate } else { p.wmo })
        {
            if placement.world_bounds.is_some_and(|p| !p.overlaps(bounds)) {
                continue;
            }
            if !work.take_placement() {
                return None;
            }
            if !placement.wmo {
                complete = false;
                continue;
            }
            let Some(path) = placement.path.as_ref() else {
                complete = false;
                continue;
            };
            let Some(local_bounds) = placement.local_bounds(bounds) else {
                complete = false;
                continue;
            };
            let entry = used.entry(path.clone()).or_insert_with(|| self.model(path));
            let (Some(model_identity), Some(model)) = (entry.0, entry.1.as_ref()) else {
                complete = false;
                continue;
            };
            for (group, face) in model.group_faces_in(local_bounds) {
                if !work.take_face() {
                    return None;
                }
                if !face.bounds.overlaps(local_bounds) {
                    continue;
                }
                let triangle = face.points.map(|v| placement.world(v));
                if agent.is_some_and(|agent| !walkable_face(triangle, agent)) {
                    continue;
                }
                if let Some(height) = floor_height_at(triangle, point)
                    && (height - point.z).abs() <= FLOOR_MATCH_YARDS
                {
                    let area = WmoArea {
                        root_id: model.root_id,
                        adt_id: placement.adt_id,
                        group_id: group.group_id,
                        flags: group.flags,
                    };
                    let delta = (height - point.z).abs();
                    if let Some(old) = best.as_ref() {
                        let previous = (old.position.z - point.z).abs();
                        if strict_area && (delta - previous).abs() <= 0.20 && old.area != area {
                            ambiguous = true;
                        }
                        if delta >= previous {
                            continue;
                        }
                        if previous - delta > 0.20 {
                            ambiguous = false;
                        }
                    }
                    best = Some(FloorContact {
                        area,
                        position: Vec3 { z: height, ..point },
                        triangle,
                        tile: tile_path.clone(),
                        tile_identity,
                        model: path.clone(),
                        model_identity,
                        placement_origin: placement.origin,
                        rotation: placement.rotation,
                        scale: placement.scale,
                    });
                }
            }
        }
        // This proves a local supporting floor only, not complete collision coverage.
        if asset_identity(&tile_path) != Some(tile_identity) || !models_current(&used) {
            return None;
        }
        let assets = if strict_area {
            std::iter::once((tile_path, tile_identity))
                .chain(
                    used.into_iter()
                        .filter_map(|(path, (identity, _))| Some((path, identity?))),
                )
                .collect()
        } else {
            Vec::new()
        };
        Some(FloorProbe {
            best,
            complete,
            ambiguous,
            assets,
        })
    }

    fn floor_transition(
        &mut self,
        root: &Path,
        map: u32,
        from: Vec3,
        to: Vec3,
        agent: GroundAgent,
        work: &mut QueryWork,
    ) -> Option<FloorTransition> {
        if to.z > from.z && to.z - from.z <= agent.low_riser() && agent.supports_grade(from, to) {
            // The outdoor terrain can start just above a rising model.
            // Both XY positions must lie on that exact walkable face, with
            // the landing height confirmed by a complete floor query.
            let probe = self.floor_probe(root, map, to, Some(agent), work, true)?;
            let contact = probe.best?;
            if probe.complete
                && !probe.ambiguous
                && Self::contact_matches_pose(contact.position.z, to)
                && let Some(z) = floor_height_at(contact.triangle, from)
                && (0.0..=agent.low_riser()).contains(&(from.z - z))
            {
                return Some(FloorTransition {
                    contacts: vec![contact],
                    to,
                    ascent: true,
                });
            }
            return None;
        }
        let proof = self.support_transition(root, map, from, to, agent, work, false)?;
        (proof.contacts.first()?.triangle != proof.contacts.last()?.triangle).then_some(proof)
    }

    /// Strict structural WMO departure evidence, independent of MMAP support.
    pub(crate) fn verifies_structural_departure(
        &mut self,
        root: &Path,
        map: u32,
        from: Vec3,
        to: Vec3,
        agent: GroundAgent,
    ) -> bool {
        self.support_transition(root, map, from, to, agent, &mut QueryWork::default(), true)
            .is_some_and(|proof| proof.current())
    }

    #[allow(clippy::too_many_arguments)]
    fn support_transition(
        &mut self,
        root: &Path,
        map: u32,
        from: Vec3,
        to: Vec3,
        agent: GroundAgent,
        work: &mut QueryWork,
        strict: bool,
    ) -> Option<FloorTransition> {
        let drop = from.z - to.z;
        if drop <= CONTACT_EPSILON as f32
            || drop > agent.low_riser()
            || !agent.supports_grade(from, to)
        {
            return None;
        }
        let probes = crate::detour::local_segment_points(from, to)?;
        let mut contacts = Vec::<FloorContact>::with_capacity(probes.len());
        for p in probes {
            let point = Vec3::new(p[0], p[1], p[2]);
            let contact = if strict {
                let probe = self.floor_probe(root, map, point, Some(agent), work, true)?;
                if !probe.complete || probe.ambiguous {
                    return None;
                }
                probe.best?
            } else {
                self.floor_contact(root, map, point, Some(agent), work)?
            };
            let z = contact.position.z;
            if z < to.z - CONTACT_EPSILON as f32
                || z > from.z + CONTACT_EPSILON as f32
                || (z - point.z).abs() > agent.low_riser() + CONTACT_EPSILON as f32
            {
                return None;
            }
            if let Some(previous) = contacts.last()
                && (!previous.same_placement(&contact)
                    || contact.position.z > previous.position.z + CONTACT_EPSILON as f32
                    || !agent.supports_grade(previous.position, contact.position))
            {
                return None;
            }
            contacts.push(contact);
        }
        let first = contacts.first()?;
        let last = contacts.last()?;
        if (first.position.z - from.z).abs() > CONTACT_EPSILON as f32
            || (last.position.z - to.z).abs() > CONTACT_EPSILON as f32
        {
            return None;
        }
        Some(FloorTransition {
            contacts,
            to,
            ascent: false,
        })
    }

    /// Check the continuously swept upright body, not merely an endpoint or
    /// a center-height ray. Unknown is separate from an actual triangle hit.
    pub(crate) fn clearance(
        &mut self,
        root: &Path,
        map: u32,
        from: Vec3,
        to: Vec3,
        agent: GroundAgent,
    ) -> StaticClearance {
        self.clearance_evidence(root, map, from, to, agent).0
    }

    pub(crate) fn clearance_evidence(
        &mut self,
        root: &Path,
        map: u32,
        from: Vec3,
        to: Vec3,
        agent: GroundAgent,
    ) -> (StaticClearance, Option<String>) {
        use StaticClearance::*;
        if !from.is_finite() || !to.is_finite() || !agent.valid() || from.distance(to) > 10. {
            return (Unknown, None);
        }
        let Some((tree_path, tree_identity)) = self.tiled_map(root, map) else {
            return (Unknown, None);
        };
        let from = as_point(from);
        let to = as_point(to);
        let radius = f64::from(agent.radius);
        let height = f64::from(agent.height);
        // The lower hemisphere starts just above the supported floor.
        let spine_bottom = radius + CONTACT_EPSILON;
        let spine_top = (height - radius).max(spine_bottom);
        let a0 = add(from, [0., 0., spine_bottom]);
        let a1 = add(from, [0., 0., spine_top]);
        let b0 = add(to, [0., 0., spine_bottom]);
        let b1 = add(to, [0., 0., spine_top]);
        let swept = [[a0, b0, b1], [a0, b1, a1]];
        let bounds = Bounds {
            low: [
                from[0].min(to[0]) - radius,
                from[1].min(to[1]) - radius,
                from[2].min(to[2]),
            ],
            high: [
                from[0].max(to[0]) + radius,
                from[1].max(to[1]) + radius,
                from[2].max(to[2]) + height + CONTACT_EPSILON,
            ],
        };
        let grid = |p: f64| grid_coordinate(p as f32).ok().map(|x| x as u32);
        let (Some(min_x), Some(max_x), Some(min_y), Some(max_y)) = (
            grid(bounds.high[0]),
            grid(bounds.low[0]),
            grid(bounds.high[1]),
            grid(bounds.low[1]),
        ) else {
            return (Unknown, None);
        };
        // A bounded local sweep may cross a tile seam. Every touched tile is
        // required; an absent tile is not proof of an empty world.
        if max_x - min_x > 1 || max_y - min_y > 1 {
            return (Unknown, None);
        }

        let mut covered = true;
        let mut hit = None;
        let mut separating = false;
        let mut transition = None::<Option<FloorTransition>>;
        let mut used_transition = false;
        let mut used = BTreeMap::new();
        let mut used_tiles = BTreeMap::new();
        let mut work = QueryWork::default();
        'tiles: for x in min_x..=max_x {
            for y in min_y..=max_y {
                let tile_path = root.join(format!("{map:03}_{y:02}_{x:02}.vmtile"));
                let Some(placements) = self.tile(&tile_path) else {
                    covered = false;
                    continue;
                };
                let Some((identity, _)) = self.tiles.get(&tile_path) else {
                    return (Unknown, None);
                };
                used_tiles.insert(tile_path.clone(), *identity);
                for placement in placements.iter() {
                    if placement.world_bounds.is_some_and(|p| !p.overlaps(bounds)) {
                        continue;
                    }
                    if !work.take_placement() {
                        covered = false;
                        break 'tiles;
                    }
                    let Some(path) = placement.path.as_ref() else {
                        covered = false;
                        continue;
                    };
                    let Some(local_bounds) = placement.local_bounds(bounds) else {
                        covered = false;
                        continue;
                    };
                    let (model_identity, model) =
                        used.entry(path.clone()).or_insert_with(|| self.model(path));
                    let Some(model) = model else {
                        covered = false;
                        continue;
                    };
                    for face in model.faces_in(local_bounds) {
                        if !work.take_face() {
                            covered = false;
                            break 'tiles;
                        }
                        if !face.bounds.overlaps(local_bounds) {
                            continue;
                        }
                        let triangle = face.points.map(|v| placement.world(v));
                        if support_contact(triangle, from, to, agent, placement.wmo) {
                            continue;
                        }
                        let distance = swept
                            .iter()
                            .map(|body| triangle_distance_squared(*body, triangle))
                            .fold(f64::INFINITY, f64::min);
                        if distance <= radius * radius {
                            // A verified low transition may touch the supporting
                            // face or its edge during the upright body sweep.
                            if placement.wmo {
                                let evidence = transition.get_or_insert_with(|| {
                                    self.floor_transition(
                                        root,
                                        map,
                                        Vec3::new(from[0] as f32, from[1] as f32, from[2] as f32),
                                        Vec3::new(to[0] as f32, to[1] as f32, to[2] as f32),
                                        agent,
                                        &mut work,
                                    )
                                });
                                if evidence.as_ref().is_some_and(|trace| {
                                    trace.supports(
                                        triangle,
                                        placement,
                                        &tile_path,
                                        *model_identity,
                                        agent,
                                    )
                                }) {
                                    used_transition = true;
                                    continue;
                                }
                            }
                            // A current server pose or prior support contact can
                            // already overlap the conservative body margin.
                            // Allow separation, never movement deeper into a
                            // face. The swept minimum must occur at the start.
                            let start_distance = segment_triangle_squared(a0, a1, triangle);
                            let end_distance = segment_triangle_squared(b0, b1, triangle);
                            if start_distance > CONTACT_EPSILON * CONTACT_EPSILON
                                && distance + 1e-8 >= start_distance
                                && end_distance > start_distance + 1e-8
                            {
                                separating = true;
                                continue;
                            }
                            hit = Some(path.file_name().map_or_else(
                                || "unknown_model".to_owned(),
                                |name| name.to_string_lossy().into_owned(),
                            ));
                            break 'tiles;
                        }
                    }
                }
            }
        }
        // A positive hit still depends on the observed asset revisions.
        if asset_identity(&tree_path) != Some(tree_identity)
            || used_tiles
                .iter()
                .any(|(path, identity)| asset_identity(path) != Some(*identity))
            || !models_current(&used)
            || (used_transition
                && !transition
                    .as_ref()
                    .and_then(Option::as_ref)
                    .is_some_and(FloorTransition::current))
        {
            return (Unknown, None);
        }
        if hit.is_some() {
            (Blocked, hit)
        } else if covered && separating {
            (Separating, None)
        } else if covered {
            (Clear, None)
        } else {
            (Unknown, None)
        }
    }
}

fn touch(order: &mut VecDeque<PathBuf>, path: &Path) {
    order.retain(|known| known != path);
    order.push_back(path.to_owned());
}

fn models_current(models: &BTreeMap<PathBuf, ModelEntry>) -> bool {
    models
        .iter()
        .all(|(path, (identity, _))| asset_identity(path) == *identity)
}

fn reader(bytes: &[u8]) -> Result<PacketReader<'_>> {
    let mut r = PacketReader::new(bytes);
    ensure!(r.take(8)? == b"VMAP_4.8", "unsupported VMAP");
    Ok(r)
}

fn read_xyz(r: &mut PacketReader<'_>) -> Result<[f32; 3]> {
    Ok([r.f32()?, r.f32()?, r.f32()?])
}

fn placements(root: &Path, bytes: &[u8]) -> Result<Vec<Placement>> {
    let mut r = reader(bytes)?;
    let count = r.u32()? as usize;
    ensure!(
        count <= MAX_PLACEMENTS && count <= r.remaining() / 46,
        "invalid VMAP placement count"
    );
    let mut result = Vec::with_capacity(count);
    for _ in 0..count {
        let flags = r.u32()?;
        let adt_id = i32::from(u16::from_le_bytes(r.take(2)?.try_into()?));
        r.skip(4)?;
        let pos = read_xyz(&mut r)?;
        let rot = read_xyz(&mut r)?;
        let scale = r.f32()?;
        let world_bounds = if flags & 4 != 0 {
            let low = read_xyz(&mut r)?.map(f64::from);
            let high = read_xyz(&mut r)?.map(f64::from);
            // Keep bounds even for unresolved models, so unknown coverage is
            // local to the missing placement, not the entire tile.
            Bounds::new(
                [
                    f64::from(ORIGIN) - high[0],
                    f64::from(ORIGIN) - high[1],
                    low[2],
                ],
                [
                    f64::from(ORIGIN) - low[0],
                    f64::from(ORIGIN) - low[1],
                    high[2],
                ],
            )
        } else {
            None
        };
        let len = r.u32()? as usize;
        let raw = r.take(len)?;
        r.skip(4)?;
        let name = std::str::from_utf8(raw)
            .ok()
            .map(|s| s.trim_end_matches('\0'));
        let name = name.filter(|name| {
            !name.contains(['/', '\\', '\0'])
                && name.len() <= 500
                && (name.to_ascii_lowercase().ends_with(".wmo")
                    || name.to_ascii_lowercase().ends_with(".m2"))
        });
        let valid =
            pos.iter().chain(rot.iter()).all(|v| v.is_finite()) && scale.is_finite() && scale > 0.;
        let path = name
            .filter(|_| valid)
            .map(|name| root.join(format!("{name}.vmo")));
        result.push(Placement {
            path,
            world_bounds,
            origin: pos.map(f64::from),
            rotation: rotation_zyx(rot),
            scale: f64::from(scale),
            wmo: flags & 1 == 0 && name.is_some_and(|n| n.to_ascii_lowercase().ends_with(".wmo")),
            area_candidate: flags & 1 == 0,
            adt_id,
        });
    }
    ensure!(r.remaining() == 0, "unexpected VMAP tile payload");
    Ok(result)
}

fn model_faces(bytes: &[u8]) -> Result<CollisionModel> {
    let mut r = reader(bytes)?;
    ensure!(r.take(4)? == b"WMOD", "missing model");
    r.skip(4)?;
    let root_id = r.u32()? as i32;
    ensure!(r.take(4)? == b"GMOD", "missing groups");
    let count = r.u32()? as usize;
    ensure!(count <= r.remaining() / 44, "invalid model group count");
    let mut groups = Vec::new();
    let mut face_count = 0usize;
    for _ in 0..count {
        r.skip(24)?;
        let flags = r.u32()?;
        let group_id = r.u32()? as i32;
        ensure!(r.take(4)? == b"VERT", "missing vertices");
        r.skip(4)?;
        let count = r.u32()? as usize;
        if count == 0 {
            continue;
        }
        ensure!(
            count <= r.remaining() / 12 && count <= 1_000_000,
            "truncated vertices"
        );
        let mut vertices = Vec::with_capacity(count);
        for _ in 0..count {
            let v = read_xyz(&mut r)?;
            ensure!(v.iter().all(|x| x.is_finite()), "non-finite model vertex");
            vertices.push(v);
        }
        ensure!(r.take(4)? == b"TRIM", "missing triangles");
        r.skip(4)?;
        let count = r.u32()? as usize;
        ensure!(
            count <= r.remaining() / 12 && face_count + count <= MAX_MODEL_FACES,
            "oversized model"
        );
        let mut faces = Vec::with_capacity(count);
        for _ in 0..count {
            let mut face: Triangle = [[0.; 3]; 3];
            for v in &mut face {
                let i = r.u32()? as usize;
                ensure!(i < vertices.len(), "invalid vertex");
                *v = vertices[i];
            }
            let points = face.map(|v| v.map(f64::from));
            let bounds = Bounds::from_points(points)
                .ok_or_else(|| anyhow::anyhow!("invalid collision face bounds"))?;
            faces.push(ModelFace { points, bounds });
        }
        if !faces.is_empty() {
            let bounds = Bounds::from_points(faces.iter().flat_map(|face| face.points))
                .ok_or_else(|| anyhow::anyhow!("invalid collision group bounds"))?;
            face_count += faces.len();
            groups.push(ModelGroup {
                flags,
                group_id,
                bounds,
                faces,
            });
        }
        ensure!(r.take(4)? == b"MBIH", "missing mesh tree");
        r.skip(24)?;
        for _ in 0..2 {
            let n = r.u32()? as usize;
            ensure!(n <= r.remaining() / 4, "invalid mesh tree");
            r.skip(n * 4)?;
        }
        ensure!(r.take(4)? == b"LIQU", "missing liquid");
        let n = r.u32()? as usize;
        r.skip(n)?;
    }
    Ok(CollisionModel {
        root_id,
        groups,
        face_count,
    })
}

fn as_point(p: Vec3) -> Point {
    [f64::from(p.x), f64::from(p.y), f64::from(p.z)]
}
fn add(a: Point, b: Point) -> Point {
    std::array::from_fn(|i| a[i] + b[i])
}
fn sub(a: Point, b: Point) -> Point {
    std::array::from_fn(|i| a[i] - b[i])
}
fn mul(a: Point, scale: f64) -> Point {
    a.map(|x| x * scale)
}
fn dot(a: Point, b: Point) -> f64 {
    (0..3).map(|i| a[i] * b[i]).sum()
}
fn cross(a: Point, b: Point) -> Point {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn norm2(a: Point) -> f64 {
    dot(a, a)
}
fn edges(t: [Point; 3]) -> [(Point, Point); 3] {
    [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])]
}

fn floor_height_at(triangle: [Point; 3], point: Vec3) -> Option<f32> {
    let [a, b, c] = triangle.map(|v| [v[0] as f32, v[2] as f32, v[1] as f32]);
    triangle_height_xz(point.x, point.y, a, b, c)
}

fn plane_height(triangle: [Point; 3], point: Point) -> Option<f64> {
    let n = cross(sub(triangle[1], triangle[0]), sub(triangle[2], triangle[0]));
    (n[2].abs() > 1e-9).then(|| {
        triangle[0][2]
            - (n[0] * (point[0] - triangle[0][0]) + n[1] * (point[1] - triangle[0][1])) / n[2]
    })
}

fn walkable_face(triangle: [Point; 3], agent: GroundAgent) -> bool {
    let n = cross(sub(triangle[1], triangle[0]), sub(triangle[2], triangle[0]));
    let len = norm2(n).sqrt();
    len > 1e-9 && n[2].abs() / len >= f64::from(agent.slope_degrees).to_radians().cos()
}

fn support_contact(
    triangle: [Point; 3],
    from: Point,
    to: Point,
    agent: GroundAgent,
    wmo: bool,
) -> bool {
    // Ignore only geometry below the foot plane, a small verified low riser,
    // or a walkable face whose plane matches both supported endpoints. A wall,
    // fence, overhang, or unrelated elevated floor is not support.
    let top = triangle
        .iter()
        .map(|p| p[2])
        .fold(f64::NEG_INFINITY, f64::max);
    if top <= from[2].min(to[2]) + CONTACT_EPSILON {
        return true;
    }
    // M2 collision is not authorized supporting floor. In particular a
    // narrow fence top cannot make the prop transparent to the body.
    if !wmo {
        return false;
    }
    let rise = (from[2] - to[2]).abs();
    let bottom = triangle.iter().map(|p| p[2]).fold(f64::INFINITY, f64::min);
    // Stair risers can touch the rear of an upright body while descending.
    // Only a low riser matching the verified upper foot may be contact;
    // testing the whole triangle's height excludes tall walls.
    if top - bottom <= f64::from(agent.low_riser()) + CONTACT_EPSILON
        && rise > CONTACT_EPSILON
        && (top - from[2].max(to[2])).abs() <= SUPPORT_MATCH_YARDS
    {
        return true;
    }
    walkable_face(triangle, agent)
        && [from, to].into_iter().all(|p| {
            plane_height(triangle, p).is_some_and(|h| (p[2] - h).abs() <= SUPPORT_MATCH_YARDS)
        })
}

fn point_segment_squared(p: Point, a: Point, b: Point) -> f64 {
    let ab = sub(b, a);
    let length = norm2(ab);
    let t = if length > 1e-16 {
        (dot(sub(p, a), ab) / length).clamp(0., 1.)
    } else {
        0.
    };
    norm2(sub(p, add(a, mul(ab, t))))
}

fn point_triangle_squared(p: Point, t: [Point; 3]) -> f64 {
    let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
    let length = norm2(n);
    if length > 1e-16 {
        let signed = dot(sub(p, t[0]), n);
        let projected = sub(p, mul(n, signed / length));
        if edges(t)
            .iter()
            .all(|&(a, b)| dot(cross(sub(b, a), sub(projected, a)), n) >= -1e-10)
        {
            return signed * signed / length;
        }
    }
    edges(t)
        .into_iter()
        .map(|(a, b)| point_segment_squared(p, a, b))
        .fold(f64::INFINITY, f64::min)
}

fn segment_segment_squared(a: Point, b: Point, c: Point, d: Point) -> f64 {
    let u = sub(b, a);
    let v = sub(d, c);
    let w = sub(a, c);
    let uu = norm2(u);
    let vv = norm2(v);
    let uv = dot(u, v);
    let uw = dot(u, w);
    let vw = dot(v, w);
    let det = uu * vv - uv * uv;
    let mut best = point_segment_squared(a, c, d)
        .min(point_segment_squared(b, c, d))
        .min(point_segment_squared(c, a, b))
        .min(point_segment_squared(d, a, b));
    if det > 1e-16 {
        let s = (uv * vw - vv * uw) / det;
        let t = (uu * vw - uv * uw) / det;
        if (0. ..=1.).contains(&s) && (0. ..=1.).contains(&t) {
            best = best.min(norm2(sub(add(a, mul(u, s)), add(c, mul(v, t)))));
        }
    }
    best
}

fn segment_intersects_triangle(a: Point, b: Point, t: [Point; 3]) -> bool {
    let n = cross(sub(t[1], t[0]), sub(t[2], t[0]));
    let dir = sub(b, a);
    let denominator = dot(n, dir);
    if denominator.abs() <= 1e-12 {
        return false;
    }
    let fraction = dot(n, sub(t[0], a)) / denominator;
    (0. ..=1.).contains(&fraction) && point_triangle_squared(add(a, mul(dir, fraction)), t) <= 1e-12
}

fn segment_triangle_squared(a: Point, b: Point, t: [Point; 3]) -> f64 {
    if segment_intersects_triangle(a, b, t) {
        return 0.;
    }
    edges(t)
        .into_iter()
        .map(|(u, v)| segment_segment_squared(a, b, u, v))
        .fold(
            point_triangle_squared(a, t).min(point_triangle_squared(b, t)),
            f64::min,
        )
}

// The swept capsule is a sphere-radius expansion of a quadrilateral, split
// into two triangles. This computes continuous distance, including edge/face
// crossings between endpoints (not a set of rays or sparse body probes).
fn triangle_distance_squared(a: [Point; 3], b: [Point; 3]) -> f64 {
    if edges(a)
        .into_iter()
        .any(|(x, y)| segment_intersects_triangle(x, y, b))
        || edges(b)
            .into_iter()
            .any(|(x, y)| segment_intersects_triangle(x, y, a))
    {
        return 0.;
    }
    let mut best = a
        .into_iter()
        .map(|p| point_triangle_squared(p, b))
        .chain(b.into_iter().map(|p| point_triangle_squared(p, a)))
        .fold(f64::INFINITY, f64::min);
    for (x, y) in edges(a) {
        for (u, v) in edges(b) {
            best = best.min(segment_segment_squared(x, y, u, v));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent() -> GroundAgent {
        GroundAgent {
            radius: 0.53333,
            height: 1.6,
            slope_degrees: 60.,
            climb: 1.6,
        }
    }

    #[test]
    fn cache_and_retained_evidence_reject_same_size_same_mtime_wall_replacement() {
        let root = FixtureDirectory::new();
        let tree = root.0.join("000.vmtree");
        let tile = root.0.join("000_32_31.vmtile");
        fs::write(&tree, b"VMAP_4.8\x01NODE").unwrap();
        fs::write(
            root.0.join("fixture.m2.vmo"),
            model_bytes([[0., -1., 0.], [0., 1., 0.], [0., 0., 2.]]),
        )
        .unwrap();
        let write_wall = |x: f32| {
            fs::write(
                &tile,
                tile_bytes("fixture.m2", 5, [x, -10., 0.], [x, -11., 0.], [x, -9., 2.]),
            )
            .unwrap()
        };
        let query = |c: &mut FloorCache| {
            c.clearance(
                &root.0,
                0,
                Vec3::new(10., -10., 0.),
                Vec3::new(11.5, -10., 0.),
                agent(),
            )
        };
        let mut cache = FloorCache::default();
        write_wall(40.);
        let stamp = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(123456789);
        let set_stamp = || {
            fs::File::options()
                .write(true)
                .open(&tile)
                .unwrap()
                .set_modified(stamp)
                .unwrap()
        };
        set_stamp();
        let before = asset_identity(&tile).unwrap();
        assert_eq!(query(&mut cache), StaticClearance::Clear);
        write_wall(11.);
        set_stamp();
        let after = asset_identity(&tile).unwrap();
        assert_eq!(before.0, after.0);
        assert_eq!(before.1.modified(), after.1.modified());
        assert_ne!(before, after);
        let current = query(&mut FloorCache::default());
        let cached = query(&mut cache);

        assert_eq!(current, StaticClearance::Blocked);
        assert_eq!(cached, current);
    }

    struct FixtureDirectory(PathBuf);
    impl FixtureDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "wow-static-geometry-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for FixtureDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn model_bytes(vertices: Triangle) -> Vec<u8> {
        let mut data = b"VMAP_4.8WMOD".to_vec();
        data.extend([0; 8]);
        data.extend(b"GMOD");
        data.extend(1_u32.to_le_bytes());
        data.extend([0; 32]);
        data.extend(b"VERT");
        data.extend([0; 4]);
        data.extend(3_u32.to_le_bytes());
        for p in vertices {
            for v in p {
                data.extend(v.to_le_bytes());
            }
        }
        data.extend(b"TRIM");
        data.extend([0; 4]);
        data.extend(1_u32.to_le_bytes());
        for index in [0_u32, 1, 2] {
            data.extend(index.to_le_bytes());
        }
        data.extend(b"MBIH");
        data.extend([0; 32]);
        data.extend(b"LIQU");
        data.extend([0; 4]);
        data
    }

    fn tile_bytes(name: &str, flags: u32, pos: [f32; 3], low: [f32; 3], high: [f32; 3]) -> Vec<u8> {
        let mut data = b"VMAP_4.8".to_vec();
        data.extend(1_u32.to_le_bytes());
        data.extend(flags.to_le_bytes());
        data.extend([0; 6]);
        let pos = [ORIGIN - pos[0], ORIGIN - pos[1], pos[2]];
        for v in pos {
            data.extend(v.to_le_bytes());
        }
        data.extend([0; 12]); // identity rotation
        data.extend(1_f32.to_le_bytes());
        for v in [
            ORIGIN - high[0],
            ORIGIN - high[1],
            low[2],
            ORIGIN - low[0],
            ORIGIN - low[1],
            high[2],
        ] {
            data.extend(v.to_le_bytes());
        }
        data.extend((name.len() as u32).to_le_bytes());
        data.extend(name.as_bytes());
        data.extend([0; 4]);
        data
    }

    #[test]
    fn separating_sweep_never_deepens_crosses_or_hits_another_face() {
        let root = FixtureDirectory::new();
        let tile = root.0.join("000_32_31.vmtile");
        fs::write(root.0.join("000.vmtree"), b"VMAP_4.8\x01NODE").unwrap();
        let wall = model_bytes([[0., -1., 0.], [0., 1., 0.], [0., 0., 2.]]);
        fs::write(root.0.join("fixture.m2.vmo"), &wall).unwrap();
        let first = tile_bytes(
            "fixture.m2",
            5,
            [11., -10., 0.],
            [11., -11., 0.],
            [11., -9., 2.],
        );
        fs::write(&tile, &first).unwrap();
        let mut cache = FloorCache::default();
        let from = Vec3::new(10.6, -10., 0.);
        let away = Vec3::new(10., -10., 0.);
        assert_eq!(
            cache.clearance(&root.0, 0, from, away, agent()),
            StaticClearance::Separating
        );
        assert_eq!(
            cache.clearance(&root.0, 0, from, Vec3::new(10.8, -10., 0.), agent()),
            StaticClearance::Blocked
        );
        assert_eq!(
            cache.clearance(&root.0, 0, from, Vec3::new(11.4, -10., 0.), agent()),
            StaticClearance::Blocked
        );
        let second = tile_bytes(
            "second.m2",
            5,
            [9.6, -10., 0.],
            [9.6, -11., 0.],
            [9.6, -9., 2.],
        );
        let mut both = first;
        both[8..12].copy_from_slice(&2_u32.to_le_bytes());
        both.extend_from_slice(&second[12..]);
        fs::write(&tile, &both).unwrap();
        assert_eq!(
            cache.clearance(&root.0, 0, from, away, agent()),
            StaticClearance::Unknown
        );
        fs::write(root.0.join("second.m2.vmo"), &wall).unwrap();
        assert_eq!(
            cache.clearance(&root.0, 0, from, away, agent()),
            StaticClearance::Blocked
        );
    }

    #[test]
    fn unresolved_coverage_is_spatial_and_model_changes_invalidate_evidence() {
        let root = FixtureDirectory::new();
        let tile = root.0.join("000_32_31.vmtile");
        let model = root.0.join("fixture.m2.vmo");
        let mut cache = FloorCache::default();
        let from = Vec3::new(10., -10., 0.);
        let to = Vec3::new(11.5, -10., 0.);
        assert_eq!(
            cache.clearance(&root.0, 0, from, to, agent()),
            StaticClearance::Unknown
        );
        let tree = root.0.join("000.vmtree");
        fs::write(&tree, b"VMAP_4.8\x00NODE").unwrap();
        assert_eq!(
            cache.clearance(&root.0, 0, from, to, agent()),
            StaticClearance::Unknown
        );
        fs::write(&tree, b"VMAP_4.8\x01NODE").unwrap();
        fs::write(
            &tile,
            tile_bytes(
                "unrelated.m2",
                5,
                [40., -10., 0.],
                [39., -11., 0.],
                [41., -9., 2.],
            ),
        )
        .unwrap();
        assert_eq!(
            cache.clearance(&root.0, 0, from, to, agent()),
            StaticClearance::Clear
        );
        fs::write(
            &tile,
            tile_bytes(
                "fixture.m2\0",
                5,
                [11., -10., 0.],
                [11., -11., 0.],
                [11., -9., 2.],
            ),
        )
        .unwrap();
        assert_eq!(
            cache.clearance(&root.0, 0, from, to, agent()),
            StaticClearance::Unknown
        );
        fs::write(
            &model,
            model_bytes([[0., -1., 0.], [0., 1., 0.], [0., 0., 2.]]),
        )
        .unwrap();
        assert_eq!(
            cache.clearance_evidence(&root.0, 0, from, to, agent()),
            (StaticClearance::Blocked, Some("fixture.m2.vmo".to_owned()))
        );
        fs::write(&model, b"malformed").unwrap();
        assert_eq!(
            cache.clearance(&root.0, 0, from, to, agent()),
            StaticClearance::Unknown
        );
        fs::remove_file(model).unwrap();
        assert_eq!(
            cache.clearance(&root.0, 0, from, to, agent()),
            StaticClearance::Unknown
        );
    }

    #[test]
    fn floor_cache_retries_missing_and_discards_changed_model() {
        let root = FixtureDirectory::new();
        let tile = root.0.join("000_32_31.vmtile");
        let model = root.0.join("floor.wmo.vmo");
        let point = Vec3::new(10., -10., 2.);
        let mut cache = FloorCache::default();
        assert_eq!(cache.height(&root.0, 0, point), None);
        fs::write(
            &tile,
            tile_bytes(
                "floor.wmo",
                4,
                [10., -10., 2.],
                [9., -11., 2.],
                [11., -9., 2.],
            ),
        )
        .unwrap();
        assert_eq!(cache.height(&root.0, 0, point), None);
        fs::write(
            &model,
            model_bytes([[-1., -1., 0.], [1., -1., 0.], [0., 1., 0.]]),
        )
        .unwrap();
        assert_eq!(cache.height(&root.0, 0, point), Some(2.));
        fs::write(&model, b"invalid").unwrap();
        assert_eq!(cache.height(&root.0, 0, point), None);
        fs::remove_file(tile).unwrap();
        assert_eq!(cache.height(&root.0, 0, point), None);
    }

    #[test]
    fn ordinary_m2_prop_cannot_supply_structural_departure_support() {
        let root = FixtureDirectory::new();
        fs::write(
            root.0.join("000_32_31.vmtile"),
            tile_bytes(
                "fixture.m2",
                5,
                [10., -10., 2.],
                [9., -11., 1.],
                [11., -9., 3.],
            ),
        )
        .unwrap();
        fs::write(
            root.0.join("fixture.m2.vmo"),
            model_bytes([[-1., -1., 0.3], [1., -1., -0.3], [0., 1., 0.]]),
        )
        .unwrap();
        let mut cache = FloorCache::default();
        assert!(!cache.verifies_structural_departure(
            &root.0,
            0,
            Vec3::new(10., -10., 2.),
            Vec3::new(10.6, -10., 1.8),
            agent(),
        ));
    }

    #[test]
    fn malformed_collision_data_is_rejected() {
        assert!(model_faces(b"VMAP_4.8WMOD").is_err());
        assert!(placements(Path::new("."), b"VMAP_4.8\x01\0\0\0").is_err());
    }

    #[test]
    fn swept_body_intersects_between_endpoints_and_off_center() {
        let a0 = [0., 0., 0.6];
        let a1 = [0., 0., 1.1];
        let b0 = [2., 0., 0.6];
        let b1 = [2., 0., 1.1];
        let swept = [[a0, b0, b1], [a0, b1, a1]];
        let obstacle = [[0.9, 0.4, 0.3], [1.1, 0.4, 1.5], [1.0, 0.4, 0.9]];
        assert!(
            swept
                .iter()
                .any(|t| triangle_distance_squared(*t, obstacle) < 0.53333_f64.powi(2))
        );
        let distant = obstacle.map(|v| add(v, [0., 0.8, 0.]));
        assert!(
            swept
                .iter()
                .all(|t| triangle_distance_squared(*t, distant) > 0.53333_f64.powi(2))
        );
    }

    #[test]
    fn legitimate_support_does_not_become_an_obstacle() {
        let ramp = [[0., -2., 0.], [2., -2., 1.], [0., 2., 0.]];
        assert!(support_contact(
            ramp,
            [0., 0., 0.],
            [1., 0., 0.5],
            agent(),
            true
        ));
        let ceiling = ramp.map(|p| add(p, [0., 0., 1.]));
        assert!(!support_contact(
            ceiling,
            [0., 0., 0.],
            [1., 0., 0.5],
            agent(),
            true
        ));
        let stair = [[0.5, -1., 0.], [0.5, 1., 0.], [0.5, -1., 0.2]];
        assert!(support_contact(
            stair,
            [0., 0., 0.],
            [1., 0., 0.2],
            agent(),
            true
        ));
        let wall = [[0.5, -1., 0.], [0.5, 1., 0.], [0.5, -1., 2.]];
        assert!(!support_contact(
            wall,
            [0., 0., 0.],
            [1., 0., 0.2],
            agent(),
            true
        ));
    }

    #[test]
    fn grade_rejects_captured_ascent_and_accepts_ramp_and_low_riser() {
        let a = agent();
        assert!(!a.supports_grade(
            Vec3::new(-9159.589, -99.718, 74.198),
            Vec3::new(-9159.686, -99.639, 74.903)
        ));
        assert!(!a.supports_grade(
            Vec3::new(-8995.992, -107.197, 85.935),
            Vec3::new(-8996.255, -107.187, 86.573)
        ));
        assert!(a.supports_grade(Vec3::default(), Vec3::new(0.5, 0., 0.5)));
        assert!(a.supports_grade(Vec3::default(), Vec3::new(0.1, 0., 0.2)));
        assert!(!a.supports_grade(Vec3::default(), Vec3::new(0., 0., 0.2)));
    }

    #[test]
    #[ignore = "needs local extracted VMAP assets"]
    fn captured_obstacle_steps_intersect_collision_models() {
        let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap()).join("vmaps");
        let mut cache = FloorCache::default();
        for (model, from, to) in [
            // The original terrain-height step still intersects the ramp.
            (
                "Md_Icecave.wmo.vmo",
                Vec3::new(-6487.8584, 485.7239, 387.69492),
                Vec3::new(-6488.516, 485.9586, 387.6723),
            ),
            (
                "Elwynnwoodfence01.m2.vmo",
                Vec3::new(-9159.686, -99.639, 74.899),
                Vec3::new(-9160.143, -99.190, 74.691),
            ),
            (
                "Elwynntreecanopy02.m2.vmo",
                Vec3::new(-8_994.61, -107.461, 85.808),
                Vec3::new(-8995.315, -107.326, 85.865),
            ),
            (
                "Duskwoodabandoned_Human_Farm.wmo.vmo",
                Vec3::new(1987.7947, 1582.1227, 81.70804),
                Vec3::new(1987.1401, 1582.3085, 81.805115),
            ),
            (
                "Duskwoodabandoned_Human_Farm.wmo.vmo",
                Vec3::new(1987.1433, 1582.3076, 81.80471),
                Vec3::new(1986.4668, 1582.4998, 81.73149),
            ),
            (
                "Crate02.m2.vmo",
                Vec3::new(-6219.5044, 321.47955, 383.23325),
                Vec3::new(-6219.4116, 321.0356, 383.25516),
            ),
            (
                "Dunmoroghstonefence01.m2.vmo",
                Vec3::new(-5585.736, -476.40277, 397.6889),
                Vec3::new(-5586.2207, -476.88733, 397.55652),
            ),
            (
                "Md_Icecave02.wmo.vmo",
                Vec3::new(-5671.266, 722.6027, 388.87793),
                Vec3::new(-5671.085, 724.0886, 388.89444),
            ),
        ] {
            assert_eq!(
                cache.clearance_evidence(&root, 0, from, to, agent()),
                (StaticClearance::Blocked, Some(model.to_owned()))
            );
        }
    }

    #[test]
    #[ignore = "needs local extracted VMAP assets"]
    fn recorded_inn_stair_contact_can_clear_without_ignoring_railings() {
        let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap()).join("vmaps");
        let mut cache = FloorCache::default();
        for (from, to) in [
            (
                Vec3::new(-5597.771, -532.82733, 399.52548),
                Vec3::new(-5_597.41, -533.2443, 399.0959),
            ),
            (
                Vec3::new(-5_597.41, -533.2443, 399.0959),
                Vec3::new(-5597.389, -533.944, 399.09595),
            ),
        ] {
            assert!(matches!(
                cache.clearance(&root, 0, from, to, agent()),
                StaticClearance::Clear | StaticClearance::Separating
            ));
        }
    }

    #[test]
    #[ignore = "needs local extracted VMAP assets"]
    fn large_stormwind_model_only_checks_intersecting_groups() {
        let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap()).join("vmaps");
        let model = model_faces(&fs::read(root.join("Stormwind.wmo.vmo")).unwrap()).unwrap();
        assert!(model.face_count > 250_000);
        assert!(model.groups.len() > 200);
        let mut cache = FloorCache::default();
        let from = Vec3::new(-9387.897, 4.4794, 60.70788);
        let to = Vec3::new(-9387.26, 4.21395, 60.75773);
        // A first cold query can spend its budget loading the model. The
        // warm query must resolve this local sweep, not reject the entire
        // valid city model because unrelated groups are large.
        let _ = cache.clearance(&root, 0, from, to, agent());
        let outcome = cache.clearance_evidence(&root, 0, from, to, agent());
        assert_eq!(
            outcome,
            (StaticClearance::Clear, None),
            "nearby static coverage must resolve: {outcome:?}"
        );
    }

    #[test]
    #[ignore = "needs local maps and vmaps"]
    fn tunnel_floor() {
        let vmaps = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap()).join("vmaps");
        let mut cache = FloorCache::default();
        for (point, expected) in [
            (Vec3::new(-6178.96, 131.833, 425.442), 425.215),
            (Vec3::new(-6131.969, 75.54, 417.728), 417.307),
        ] {
            let floor = cache
                .height(&vmaps, 0, point)
                .expect("Anvilmar Pass collision floor");
            assert!((floor - expected).abs() < 0.02);
            assert!(
                cache
                    .height(
                        &vmaps,
                        0,
                        Vec3 {
                            z: point.z + 50.,
                            ..point
                        }
                    )
                    .is_none()
            );
        }
    }
}
