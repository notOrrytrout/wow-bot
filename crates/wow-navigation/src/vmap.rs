#[derive(Clone, Debug, Default)]
pub struct VmapSource {
    pub root: String,
}

use crate::detour::{PacketReader, triangle_height_xz};
use crate::terrain::{AssetIdentity, asset_identity, grid_coordinate};
use anyhow::{Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use wow_domain::Vec3;

// AzerothCore VMAP 4.8 stores world model placements in mirrored map
// coordinates. Transform the vertices once and reuse Detour's XZ sampler.
type Triangle = [[f32; 3]; 3];
const ORIGIN: f32 = 32.0 * crate::terrain::GRID_SIZE;
pub(crate) const FLOOR_MATCH_YARDS: f32 = 1.5;

#[derive(Default)]
pub(crate) struct FloorCache {
    tile: Option<(PathBuf, AssetIdentity)>,
    models: BTreeMap<PathBuf, Option<AssetIdentity>>,
    faces: Vec<Triangle>,
}

impl FloorCache {
    pub fn height(&mut self, root: &Path, map: u32, point: Vec3) -> Option<f32> {
        let x = grid_coordinate(point.x).ok()? as u32;
        let y = grid_coordinate(point.y).ok()? as u32;
        let file = root.join(format!("{map:03}_{y:02}_{x:02}.vmtile"));
        let Some(identity) = asset_identity(&file) else {
            *self = Self::default();
            return None;
        };
        if self
            .tile
            .as_ref()
            .is_none_or(|(path, known)| path != &file || *known != identity)
            || self
                .models
                .iter()
                .any(|(path, known)| asset_identity(path) != *known)
        {
            *self = Self::default();
            let bytes = fs::read(&file).ok()?;
            let mut models = BTreeMap::new();
            let faces = placements(root, &bytes, &mut models).ok()?;
            if asset_identity(&file) != Some(identity)
                || models
                    .iter()
                    .any(|(path, known)| asset_identity(path) != *known)
            {
                return None;
            }
            self.faces = faces;
            self.models = models;
            self.tile = Some((file, identity));
        }
        self.faces
            .iter()
            .filter_map(|&[a, b, c]| triangle_height_xz(point.x, point.y, a, b, c))
            .filter(|h| (h - point.z).abs() <= FLOOR_MATCH_YARDS)
            .min_by(|a, b| (a - point.z).abs().total_cmp(&(b - point.z).abs()))
    }
}

fn reader(bytes: &[u8]) -> Result<PacketReader<'_>> {
    let mut r = PacketReader::new(bytes);
    ensure!(r.take(8)? == b"VMAP_4.8", "unsupported VMAP");
    Ok(r)
}

fn placements(
    root: &Path,
    bytes: &[u8],
    models: &mut BTreeMap<PathBuf, Option<AssetIdentity>>,
) -> Result<Vec<Triangle>> {
    let mut r = reader(bytes)?;
    let mut faces = Vec::new();
    for _ in 0..r.u32()? {
        let flags = r.u32()?;
        r.skip(6)?;
        let pos = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
        let rot = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
        let scale = r.f32()?;
        if flags & 4 != 0 {
            r.skip(24)?;
        }
        let len = r.u32()? as usize;
        let name = std::str::from_utf8(r.take(len)?)?;
        r.skip(4)?;
        // Ignore props and tilted placements. Keep the route surface as fallback.
        if flags & 1 != 0
            || rot.x != 0.
            || rot.z != 0.
            || !name.ends_with(".wmo")
            || name.contains(['/', '\\'])
            || !scale.is_finite()
            || scale <= 0.
        {
            continue;
        }
        let (sin, cos) = rot.y.to_radians().sin_cos();
        let path = root.join(format!("{name}.vmo"));
        let identity = asset_identity(&path);
        models.insert(path.clone(), identity);
        if identity.is_none() {
            continue;
        }
        let data = fs::read(&path)?;

        let transform = |x: f32, y: f32, z: f32| {
            [
                ORIGIN - pos.x - scale * (x * cos - y * sin),
                pos.z + scale * z,
                ORIGIN - pos.y - scale * (x * sin + y * cos),
            ]
        };
        if let Ok(model) = model_faces(&data, transform) {
            ensure!(
                faces.len() + model.len() <= 1_000_000,
                "oversized collision tile"
            );
            faces.extend(model);
        }
    }
    Ok(faces)
}

fn model_faces(
    bytes: &[u8],
    transform: impl Fn(f32, f32, f32) -> [f32; 3],
) -> Result<Vec<Triangle>> {
    let mut r = reader(bytes)?;
    ensure!(r.take(4)? == b"WMOD", "missing model");
    r.skip(8)?;
    ensure!(r.take(4)? == b"GMOD", "missing groups");
    let mut faces = Vec::new();
    for _ in 0..r.u32()? {
        r.skip(32)?;
        ensure!(r.take(4)? == b"VERT", "missing vertices");
        r.skip(4)?;
        let count = r.u32()? as usize;
        if count == 0 {
            continue;
        }
        ensure!(count <= r.remaining() / 12, "truncated vertices");
        let mut vertices = Vec::with_capacity(count);
        for _ in 0..count {
            vertices.push(transform(r.f32()?, r.f32()?, r.f32()?));
        }
        ensure!(r.take(4)? == b"TRIM", "missing triangles");
        r.skip(4)?;
        for _ in 0..r.u32()? {
            let mut face = [[0.; 3]; 3];
            for v in &mut face {
                let i = r.u32()? as usize;
                ensure!(i < vertices.len(), "invalid vertex");
                *v = vertices[i];
            }
            faces.push(face);
        }
        ensure!(r.take(4)? == b"MBIH", "missing mesh tree");
        r.skip(24)?;
        for _ in 0..2 {
            let n = r.u32()? as usize;
            r.skip(n * 4)?;
        }
        ensure!(r.take(4)? == b"LIQU", "missing liquid");
        let n = r.u32()? as usize;
        r.skip(n)?;
    }
    Ok(faces)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_collision_data_is_rejected() {
        assert!(model_faces(b"VMAP_4.8WMOD", |x, y, z| [x, z, y]).is_err());
        assert!(placements(Path::new("."), b"VMAP_4.8\x01\0\0\0", &mut BTreeMap::new()).is_err());
    }
    #[test]
    fn floor_cache_retries_missing_and_discards_changed_dependencies() {
        let root = std::env::temp_dir().join(format!(
            "wow-vmap-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let point = Vec3::new(0., 0., 0.);
        let tile = root.join("000_32_32.vmtile");
        let mut cache = FloorCache::default();
        assert_eq!(cache.height(&root, 0, point), None);
        assert!(cache.tile.is_none());
        fs::write(&tile, b"VMAP_4.8\0\0\0\0").unwrap();
        assert_eq!(cache.height(&root, 0, point), None);
        assert!(cache.tile.is_some());
        // Represent a previously sampled valid floor and a tracked missing
        // model. Its appearance forces a fresh parse, not stale floor reuse.
        let model = root.join("fixture.wmo.vmo");
        cache.models.insert(model.clone(), None);
        cache
            .faces
            .push([[-1., 0., -1.], [1., 0., -1.], [0., 0., 1.]]);
        assert_eq!(cache.height(&root, 0, point), Some(0.));
        fs::write(&model, b"new model").unwrap();
        assert_eq!(cache.height(&root, 0, point), None);
        fs::remove_file(&tile).unwrap();
        assert_eq!(cache.height(&root, 0, point), None);
        assert!(cache.tile.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "needs local maps and vmaps"]
    fn tunnel_floor() {
        let vmaps =
            std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap()).join("vmaps");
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
