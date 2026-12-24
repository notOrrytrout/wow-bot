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
    time::{Duration, Instant},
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
const MAX_TILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_MODEL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PLACEMENTS: usize = 50_000;
const MAX_CACHED_FACES: usize = 1_000_000;
const MAX_MODEL_FACES: usize = MAX_CACHED_FACES;
const MAX_QUERY_FACES: usize = 300_000;
const MAX_QUERY_PLACEMENTS: usize = 256;
const MAX_QUERY_TIME: Duration = Duration::from_millis(100);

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
    bounds: Bounds,
    faces: Vec<ModelFace>,
}

struct CollisionModel {
    groups: Vec<ModelGroup>,
    face_count: usize,
}

impl CollisionModel {
    // Retain the VMAP's existing group structure. Group bounds are derived
    // from the actual validated triangle vertices, not trusted header bounds.
    // The exact query budget counts only faces in intersecting groups.
    fn faces_in(&self, bounds: Bounds) -> impl Iterator<Item = &ModelFace> {
        self.groups
            .iter()
            .filter(move |group| group.bounds.overlaps(bounds))
            .flat_map(|group| group.faces.iter())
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
}

impl FloorCache {
    // Global/non-tiled map models are not covered by the tile placement
    // reader. Do not interpret a tile list as complete static coverage on
    // such a map. The server stores the tiled flag immediately after magic.
    fn tiled_map(&mut self, root: &Path, map: u32) -> Option<(PathBuf, AssetIdentity)> {
        let path = root.join(format!("{map:03}.vmtree"));
        let identity = asset_identity(&path)?;
        let tiled = if let Some((_, tiled)) = self
            .tiled_maps
            .get(&path)
            .filter(|(known, _)| *known == identity)
        {
            *tiled
        } else {
            let mut header = [0; 13];
            fs::File::open(&path).ok()?.read_exact(&mut header).ok()?;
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
        if let Some((_, placements)) = self.tiles.get(path).filter(|(known, _)| *known == identity)
        {
            touch(&mut self.tile_order, path);
            return Some(Arc::clone(placements));
        }
        if identity.0 > MAX_TILE_BYTES {
            return None;
        }
        let bytes = fs::read(path).ok()?;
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
        if let Some(entry) = self.models.get(path).filter(|entry| entry.0 == identity) {
            touch(&mut self.model_order, path);
            return entry.clone();
        }
        let model = (|| {
            if identity?.0 > MAX_MODEL_BYTES {
                return None;
            }
            let bytes = fs::read(path).ok()?;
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
        let x = grid_coordinate(point.x).ok()? as u32;
        let y = grid_coordinate(point.y).ok()? as u32;
        let path = root.join(format!("{map:03}_{y:02}_{x:02}.vmtile"));
        let placements = self.tile(&path)?;
        let identity = self.tiles.get(&path)?.0;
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
        let mut best = None::<f32>;
        let mut used = BTreeMap::new();
        let mut examined = 0usize;
        let started = Instant::now();
        for placement in placements.iter().filter(|p| p.wmo) {
            if placement.world_bounds.is_some_and(|p| !p.overlaps(bounds)) {
                continue;
            }
            let Some(path) = placement.path.as_ref() else {
                continue;
            };
            let Some(local_bounds) = placement.local_bounds(bounds) else {
                continue;
            };
            let entry = used.entry(path.clone()).or_insert_with(|| self.model(path));
            let Some(model) = entry.1.as_ref() else {
                continue;
            };
            for face in model.faces_in(local_bounds) {
                examined += 1;
                if examined > MAX_QUERY_FACES || started.elapsed() >= MAX_QUERY_TIME {
                    return None;
                }
                if !face.bounds.overlaps(local_bounds) {
                    continue;
                }
                let [a, b, c] = face.points.map(|v| {
                    let [x, y, z] = placement.world(v).map(|v| v as f32);
                    [x, z, y]
                });
                if let Some(height) = triangle_height_xz(point.x, point.y, a, b, c)
                    && (height - point.z).abs() <= FLOOR_MATCH_YARDS
                    && best.is_none_or(|old| (height - point.z).abs() < (old - point.z).abs())
                {
                    best = Some(height);
                }
            }
        }
        // M2 props never choose the supporting floor. A known WMO floor can
        // refine the routed height; this is not a claim of complete clearance.
        if asset_identity(&path) != Some(identity) || !models_current(&used) {
            return None;
        }
        best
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
        let mut used = BTreeMap::new();
        let mut used_tiles = BTreeMap::new();
        let mut examined = 0usize;
        let mut placements_examined = 0usize;
        let started = Instant::now();
        'tiles: for x in min_x..=max_x {
            for y in min_y..=max_y {
                let path = root.join(format!("{map:03}_{y:02}_{x:02}.vmtile"));
                let Some(placements) = self.tile(&path) else {
                    covered = false;
                    continue;
                };
                let Some((identity, _)) = self.tiles.get(&path) else {
                    return (Unknown, None);
                };
                used_tiles.insert(path, *identity);
                for placement in placements.iter() {
                    if placement.world_bounds.is_some_and(|p| !p.overlaps(bounds)) {
                        continue;
                    }
                    placements_examined += 1;
                    if placements_examined > MAX_QUERY_PLACEMENTS
                        || started.elapsed() >= MAX_QUERY_TIME
                    {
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
                    let (_, model) = used.entry(path.clone()).or_insert_with(|| self.model(path));
                    let Some(model) = model else {
                        covered = false;
                        continue;
                    };
                    for face in model.faces_in(local_bounds) {
                        examined += 1;
                        if examined > MAX_QUERY_FACES || started.elapsed() >= MAX_QUERY_TIME {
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
        r.skip(6)?;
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
        });
    }
    ensure!(r.remaining() == 0, "unexpected VMAP tile payload");
    Ok(result)
}

fn model_faces(bytes: &[u8]) -> Result<CollisionModel> {
    let mut r = reader(bytes)?;
    ensure!(r.take(4)? == b"WMOD", "missing model");
    r.skip(8)?;
    ensure!(r.take(4)? == b"GMOD", "missing groups");
    let count = r.u32()? as usize;
    ensure!(count <= r.remaining() / 44, "invalid model group count");
    let mut groups = Vec::new();
    let mut face_count = 0usize;
    for _ in 0..count {
        r.skip(32)?;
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
            groups.push(ModelGroup { bounds, faces });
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
    Ok(CollisionModel { groups, face_count })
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
    let n = cross(sub(triangle[1], triangle[0]), sub(triangle[2], triangle[0]));
    let len = norm2(n).sqrt();
    if len <= 1e-9 || n[2].abs() / len < f64::from(agent.slope_degrees).to_radians().cos() {
        return false;
    }
    [from, to].into_iter().all(|p| {
        let plane_height = triangle[0][2]
            - (n[0] * (p[0] - triangle[0][0]) + n[1] * (p[1] - triangle[0][1])) / n[2];
        (p[2] - plane_height).abs() <= SUPPORT_MATCH_YARDS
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
    fn captured_fence_and_tree_steps_intersect_collision_models() {
        let root = PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap()).join("vmaps");
        let mut cache = FloorCache::default();
        for (model, from, to) in [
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
