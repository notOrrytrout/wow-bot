#[derive(Clone, Debug, Default)]
pub struct VmapSource {
    pub root: String,
}

use crate::detour::{PacketReader, triangle_height_xz};
use crate::terrain::grid_coordinate;
use anyhow::{Result, ensure};
use std::{fs, path::Path};
use wow_domain::Vec3;

// AzerothCore VMAP 4.8 stores world model placements in mirrored map
// coordinates. Transform the vertices once and reuse Detour's XZ sampler.
type Triangle = [[f32; 3]; 3];
const ORIGIN: f32 = 32.0 * crate::terrain::GRID_SIZE;
pub(crate) const FLOOR_MATCH_YARDS: f32 = 1.5;

#[derive(Default)]
pub(crate) struct FloorCache {
    key: Option<(u32, u32, u32)>,
    faces: Vec<Triangle>,
}

impl FloorCache {
    pub fn height(&mut self, maps: &Path, map: u32, point: Vec3) -> Option<f32> {
        let x = grid_coordinate(point.x).ok()? as u32;
        let y = grid_coordinate(point.y).ok()? as u32;
        let key = (map, x, y);
        if self.key != Some(key) {
            let root = maps.parent()?.join("vmaps");
            let file = root.join(format!("{map:03}_{y:02}_{x:02}.vmtile"));
            self.faces = fs::read(file)
                .ok()
                .and_then(|b| placements(&root, &b).ok())
                .unwrap_or_default();
            self.key = Some(key);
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

fn placements(root: &Path, bytes: &[u8]) -> Result<Vec<Triangle>> {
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
        let Ok(data) = fs::read(root.join(format!("{name}.vmo"))) else {
            continue;
        };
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
        assert!(placements(Path::new("."), b"VMAP_4.8\x01\0\0\0").is_err());
    }
    #[test]
    #[ignore = "needs local maps and vmaps"]
    fn tunnel_floor() {
        let maps =
            std::path::PathBuf::from(std::env::var_os("WOW_TEST_DATA").unwrap()).join("maps");
        let mut cache = FloorCache::default();
        for (point, expected) in [
            (Vec3::new(-6178.96, 131.833, 425.442), 425.215),
            (Vec3::new(-6131.969, 75.54, 417.728), 417.307),
        ] {
            let floor = cache
                .height(&maps, 0, point)
                .expect("Anvilmar Pass collision floor");
            assert!((floor - expected).abs() < 0.02);
            assert!(
                cache
                    .height(
                        &maps,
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
