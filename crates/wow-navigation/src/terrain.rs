use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use crate::NavigationError;

pub(crate) const GRID_SIZE: f32 = 533.333_3;
const MAP_RESOLUTION: f32 = 128.0;
const MAP_HEADER_SIZE: usize = 44;
const HOLE_CELLS_PER_SIDE: usize = 16;
const MAP_HEIGHT_NO_HEIGHT: u32 = 0x0001;
const MAP_HEIGHT_AS_INT16: u32 = 0x0002;
const MAP_HEIGHT_AS_INT8: u32 = 0x0004;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerrainKind {
    Ground,
    Water,
    Air,
    Unknown,
}

/// Read-only AzerothCore terrain-height source. Parsed tiles are cached per worker.
#[derive(Clone)]
pub struct TerrainSampler {
    maps_dir: PathBuf,
    tiles: Arc<Mutex<HashMap<PathBuf, CachedTerrainTile>>>,
}

type CachedTerrainTile = (AssetIdentity, Arc<TerrainTile>);
pub(crate) use crate::asset::{AssetIdentity, asset_identity};

impl TerrainSampler {
    pub fn new(maps_dir: impl Into<PathBuf>) -> Result<Self, NavigationError> {
        let maps_dir = maps_dir.into();
        if !maps_dir.is_dir() {
            return Err(NavigationError::MissingNavigationData);
        }
        Ok(Self {
            maps_dir,
            tiles: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn maps_dir(&self) -> &Path {
        &self.maps_dir
    }

    pub fn ground_height(&self, map: u32, x: f32, y: f32) -> Result<f32, NavigationError> {
        let path = map_tile_path(&self.maps_dir, map, x, y)?;
        let tile = self.tile(path)?;
        tile.1.height(x, y)
    }

    /// Attach the identity of the parsed tile, not a later file at the same path.
    pub(crate) fn observed_ground_height(
        &self,
        map: u32,
        x: f32,
        y: f32,
    ) -> Option<(f32, PathBuf, AssetIdentity)> {
        let path = map_tile_path(&self.maps_dir, map, x, y).ok()?;
        let (identity, tile) = self.tile(path.clone()).ok()?;
        Some((tile.height(x, y).ok()?, path, identity))
    }

    pub(crate) fn area_ground(
        &self,
        position: wow_domain::WorldPosition,
    ) -> Option<(u16, f32, PathBuf, AssetIdentity)> {
        let path = map_tile_path(
            &self.maps_dir,
            position.map,
            position.point.x,
            position.point.y,
        )
        .ok()?;
        let (identity, tile) = self.tile(path.clone()).ok()?;
        let area = tile.area_at(position.point.x, position.point.y)?;
        let height = tile.height(position.point.x, position.point.y).ok()?;
        (asset_identity(&path) == Some(identity) && area != 0)
            .then_some((area, height, path, identity))
    }

    fn tile(&self, path: PathBuf) -> Result<CachedTerrainTile, NavigationError> {
        let Some(identity) = asset_identity(&path) else {
            self.tiles
                .lock()
                .map_err(|_| NavigationError::MissingNavigationData)?
                .remove(&path);
            return Err(NavigationError::MissingNavigationData);
        };
        if let Some(tile) = self
            .tiles
            .lock()
            .map_err(|_| NavigationError::MissingNavigationData)?
            .get(&path)
            .filter(|(known, _)| *known == identity)
            .cloned()
        {
            return Ok(tile);
        }
        let bytes = fs::read(&path).map_err(|_| NavigationError::MissingNavigationData)?;
        let tile = Arc::new(TerrainTile::parse(&bytes)?);
        if asset_identity(&path) != Some(identity) {
            return Err(NavigationError::MissingNavigationData);
        }
        let mut cache = self
            .tiles
            .lock()
            .map_err(|_| NavigationError::MissingNavigationData)?;
        if cache.len() >= 64
            && !cache.contains_key(&path)
            && let Some(old) = cache.keys().next().cloned()
        {
            cache.remove(&old);
        }
        cache.insert(path, (identity, tile.clone()));
        Ok((identity, tile))
    }
}

pub(crate) fn map_tile_path(
    root: &Path,
    map: u32,
    x: f32,
    y: f32,
) -> Result<PathBuf, NavigationError> {
    let gx = grid_coordinate(x)? as i32;
    let gy = grid_coordinate(y)? as i32;
    Ok(root.join(format!("{map:03}{gx:02}{gy:02}.map")))
}

pub(crate) fn grid_coordinate(world: f32) -> Result<f32, NavigationError> {
    let grid = 32.0 - world / GRID_SIZE;
    (0.0..64.0)
        .contains(&grid)
        .then_some(grid)
        .ok_or(NavigationError::InvalidCoordinate)
}

enum HeightGrid {
    Flat,
    U8 {
        v9: Vec<u8>,
        v8: Vec<u8>,
        scale: f32,
    },
    U16 {
        v9: Vec<u16>,
        v8: Vec<u16>,
        scale: f32,
    },
    Float {
        v9: Vec<f32>,
        v8: Vec<f32>,
    },
}

enum AreaGrid {
    Uniform(u16),
    Cells(Vec<u16>),
}

struct TerrainTile {
    area: Option<AreaGrid>,
    base: f32,
    heights: HeightGrid,
    holes: Option<Vec<u16>>,
}

impl TerrainTile {
    fn parse(bytes: &[u8]) -> Result<Self, NavigationError> {
        if bytes.get(0..4) != Some(b"MAPS") || read_u32(bytes, 4)? != 9 {
            return Err(NavigationError::MissingNavigationData);
        }
        // AREA is independent of height support. Missing/malformed area
        // evidence cannot authorize outdoors but does not change motion checks.
        let area = (|| {
            let offset = read_u32(bytes, 12).ok()? as usize;
            let size = read_u32(bytes, 16).ok()? as usize;
            if offset < MAP_HEADER_SIZE
                || offset
                    .checked_add(size)
                    .is_none_or(|end| end > read_u32(bytes, 20).unwrap_or(0) as usize)
            {
                return None;
            }
            let data = read_slice(bytes, offset, size).ok()?;
            if data.get(..4) != Some(b"AREA") {
                return None;
            }
            let flags = u16::from_le_bytes(data.get(4..6)?.try_into().ok()?);
            let uniform = u16::from_le_bytes(data.get(6..8)?.try_into().ok()?);
            match flags {
                1 if data.len() == 8 => Some(AreaGrid::Uniform(uniform)),
                0 if data.len() == 8 + 16 * 16 * 2 => {
                    Some(AreaGrid::Cells(read_u16_vec(data, 8, 16 * 16).ok()?))
                }
                _ => None,
            }
        })();
        let height_offset = read_u32(bytes, 20)? as usize;
        let height_size = read_u32(bytes, 24)? as usize;
        let holes_offset = read_u32(bytes, 36)? as usize;
        let holes_size = read_u32(bytes, 40)? as usize;
        if height_offset < MAP_HEADER_SIZE
            || (holes_size != 0
                && (holes_offset < MAP_HEADER_SIZE
                    || height_offset
                        .checked_add(height_size)
                        .is_none_or(|end| end > holes_offset)))
        {
            return Err(NavigationError::MissingNavigationData);
        }
        let height = read_slice(bytes, height_offset, height_size)?;
        if height.get(0..4) != Some(b"MHGT") {
            return Err(NavigationError::MissingNavigationData);
        }
        let flags = read_u32(height, 4)?;
        let base = read_f32(height, 8)?;
        let max = read_f32(height, 12)?;
        if !base.is_finite() || !max.is_finite() || max < base {
            return Err(NavigationError::InvalidCoordinate);
        }
        let data = 16;
        let holes = if holes_size == 0 {
            None
        } else {
            let holes = read_slice(bytes, holes_offset, holes_size)?;
            Some(read_u16_vec(
                holes,
                0,
                HOLE_CELLS_PER_SIDE * HOLE_CELLS_PER_SIDE,
            )?)
        };
        let bytes = height;
        let heights = if flags & MAP_HEIGHT_NO_HEIGHT != 0 {
            HeightGrid::Flat
        } else if flags & MAP_HEIGHT_AS_INT16 != 0 {
            HeightGrid::U16 {
                v9: read_u16_vec(bytes, data, 129 * 129)?,
                v8: read_u16_vec(bytes, data + 129 * 129 * 2, 128 * 128)?,
                scale: (max - base) / 65_535.0,
            }
        } else if flags & MAP_HEIGHT_AS_INT8 != 0 {
            HeightGrid::U8 {
                v9: read_slice(bytes, data, 129 * 129)?.to_vec(),
                v8: read_slice(bytes, data + 129 * 129, 128 * 128)?.to_vec(),
                scale: (max - base) / 255.0,
            }
        } else {
            HeightGrid::Float {
                v9: read_f32_vec(bytes, data, 129 * 129)?,
                v8: read_f32_vec(bytes, data + 129 * 129 * 4, 128 * 128)?,
            }
        };
        Ok(Self {
            area,
            base,
            heights,
            holes,
        })
    }

    fn area_at(&self, world_x: f32, world_y: f32) -> Option<u16> {
        let row = (16.0 * grid_coordinate(world_x).ok()?) as usize & 15;
        let col = (16.0 * grid_coordinate(world_y).ok()?) as usize & 15;
        match self.area.as_ref()? {
            AreaGrid::Uniform(area) => Some(*area),
            AreaGrid::Cells(cells) => cells.get(row * 16 + col).copied(),
        }
    }

    fn height(&self, world_x: f32, world_y: f32) -> Result<f32, NavigationError> {
        let x = MAP_RESOLUTION * grid_coordinate(world_x)?;
        let y = MAP_RESOLUTION * grid_coordinate(world_y)?;
        if self.holes.as_ref().is_some_and(|holes| {
            // One 16-bit mask per 8x8 height cell, and one bit per 2x2 square.
            let row = (x as usize) % 128;
            let col = (y as usize) % 128;
            let cell = (row / 8) * HOLE_CELLS_PER_SIDE + col / 8;
            let bit = (row % 8 / 2) * 4 + (col % 8 / 2);
            (holes[cell] & (1 << bit)) != 0
        }) {
            return Err(NavigationError::MissingNavigationData);
        }
        let value = match &self.heights {
            HeightGrid::Flat => self.base,
            HeightGrid::U8 {
                v9: a,
                v8: b,
                scale,
            } => sample_height(a, b, x, y, *scale, self.base),
            HeightGrid::U16 {
                v9: a,
                v8: b,
                scale,
            } => sample_height(a, b, x, y, *scale, self.base),
            HeightGrid::Float { v9: a, v8: b } => sample_height(a, b, x, y, 1.0, 0.0),
        };
        value
            .is_finite()
            .then_some(value)
            .ok_or(NavigationError::InvalidCoordinate)
    }
}

fn sample_height<T: Copy + Into<f32>>(
    v9: &[T],
    v8: &[T],
    x: f32,
    y: f32,
    scale: f32,
    base: f32,
) -> f32 {
    let row = x as usize % 128;
    let col = y as usize % 128;
    let index9 = row * 129 + col;
    let index8 = row * 128 + col;
    interpolate(
        v9[index9].into(),
        v9[index9 + 129].into(),
        v9[index9 + 1].into(),
        v9[index9 + 130].into(),
        v8[index8].into(),
        x.fract(),
        y.fract(),
    ) * scale
        + base
}

fn interpolate(h1: f32, h2: f32, h3: f32, h4: f32, h5: f32, x: f32, y: f32) -> f32 {
    let (a, b, c) = if x + y < 1.0 {
        if x > y {
            (h2 - h1, 2.0 * h5 - h2 - h1, h1)
        } else {
            (2.0 * h5 - h3 - h1, h3 - h1, h1)
        }
    } else if x > y {
        (h2 + h4 - 2.0 * h5, h4 - h2, 2.0 * h5 - h4)
    } else {
        (h4 - h3, h3 + h4 - 2.0 * h5, 2.0 * h5 - h4)
    };
    a * x + b * y + c
}

fn read_slice(bytes: &[u8], offset: usize, len: usize) -> Result<&[u8], NavigationError> {
    bytes
        .get(
            offset
                ..offset
                    .checked_add(len)
                    .ok_or(NavigationError::MissingNavigationData)?,
        )
        .ok_or(NavigationError::MissingNavigationData)
}
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, NavigationError> {
    let b = read_slice(bytes, offset, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}
fn read_f32(bytes: &[u8], offset: usize) -> Result<f32, NavigationError> {
    Ok(f32::from_bits(read_u32(bytes, offset)?))
}
fn read_u16_vec(bytes: &[u8], offset: usize, count: usize) -> Result<Vec<u16>, NavigationError> {
    read_le_vec::<2, _>(bytes, offset, count, u16::from_le_bytes)
}
fn read_f32_vec(bytes: &[u8], offset: usize, count: usize) -> Result<Vec<f32>, NavigationError> {
    let values = read_le_vec::<4, _>(bytes, offset, count, f32::from_le_bytes)?;
    if values.iter().any(|v| !v.is_finite()) {
        return Err(NavigationError::InvalidCoordinate);
    }
    Ok(values)
}

fn read_le_vec<const WIDTH: usize, T>(
    bytes: &[u8],
    offset: usize,
    count: usize,
    decode: impl Fn([u8; WIDTH]) -> T,
) -> Result<Vec<T>, NavigationError> {
    let byte_count = count
        .checked_mul(WIDTH)
        .ok_or(NavigationError::MissingNavigationData)?;
    read_slice(bytes, offset, byte_count)?
        .chunks_exact(WIDTH)
        .map(|chunk| {
            <[u8; WIDTH]>::try_from(chunk)
                .map(&decode)
                .map_err(|_| NavigationError::MissingNavigationData)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn tile_bounds_are_checked_before_truncation() {
        let root = Path::new("maps");
        let edge = GRID_SIZE * 32.0;
        assert_eq!(
            map_tile_path(root, 1, edge, edge).unwrap(),
            root.join("0010000.map")
        );
        for bad in [edge + 1.0, -edge, f32::NAN, f32::INFINITY] {
            for (x, y) in [(bad, 0.0), (0.0, bad)] {
                assert_eq!(
                    map_tile_path(root, 1, x, y),
                    Err(NavigationError::InvalidCoordinate)
                );
            }
        }
    }

    #[test]
    fn sampling_wraps_to_tile_local_cells_and_preserves_scale() {
        let mut corners = vec![0_u8; 129 * 129];
        let mut centers = vec![0_u8; 128 * 128];
        corners[127 * 129 + 1] = 4;
        centers[127 * 128 + 1] = 7;
        assert_eq!(
            sample_height(&corners, &centers, 255.0, 129.0, 2.0, 1.0),
            9.0
        );
        assert_eq!(
            sample_height(&corners, &centers, 255.5, 129.5, 2.0, 1.0),
            15.0
        );
    }

    fn flat_tile() -> Vec<u8> {
        let mut bytes = vec![0_u8; MAP_HEADER_SIZE + 16];
        bytes[0..4].copy_from_slice(b"MAPS");
        bytes[4..8].copy_from_slice(&9_u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&(MAP_HEADER_SIZE as u32).to_le_bytes());
        bytes[24..28].copy_from_slice(&16_u32.to_le_bytes());
        bytes[44..48].copy_from_slice(b"MHGT");
        bytes[48..52].copy_from_slice(&MAP_HEIGHT_NO_HEIGHT.to_le_bytes());
        bytes[52..56].copy_from_slice(&42.0_f32.to_le_bytes());
        bytes[56..60].copy_from_slice(&42.0_f32.to_le_bytes());
        bytes
    }

    #[test]
    fn terrain_area_section_is_optional_and_cannot_overlap_height_data() {
        let mut data = flat_tile();
        data.splice(44..44, [b'A', b'R', b'E', b'A', 1, 0, 17, 0]);
        data[12..16].copy_from_slice(&44u32.to_le_bytes());
        data[16..20].copy_from_slice(&8u32.to_le_bytes());
        data[20..24].copy_from_slice(&52u32.to_le_bytes());
        let tile = TerrainTile::parse(&data).unwrap();
        assert_eq!(tile.area_at(0., 0.), Some(17));
        data[16..20].copy_from_slice(&12u32.to_le_bytes());
        let tile = TerrainTile::parse(&data).unwrap();
        assert_eq!(tile.area_at(0., 0.), None);
        assert_eq!(tile.height(0., 0.).unwrap(), 42.);
    }

    #[test]
    fn truncated_height_section_does_not_read_bytes_from_other_sections() {
        let mut bytes = flat_tile();
        bytes[24..28].copy_from_slice(&8_u32.to_le_bytes());
        assert!(matches!(
            TerrainTile::parse(&bytes),
            Err(NavigationError::MissingNavigationData)
        ));
    }

    #[test]
    fn terrain_fallback_does_not_supply_a_floor_inside_a_map_hole() {
        let mut bytes = flat_tile();
        let holes_offset = bytes.len();
        let holes_len = HOLE_CELLS_PER_SIDE * HOLE_CELLS_PER_SIDE * 2;
        bytes[36..40].copy_from_slice(&(holes_offset as u32).to_le_bytes());
        bytes[40..44].copy_from_slice(&(holes_len as u32).to_le_bytes());
        bytes.resize(holes_offset + holes_len, 0);
        // Row 3, column 6 are covered by hole bit 7 (four columns per row).
        bytes[holes_offset..holes_offset + 2].copy_from_slice(&(1_u16 << 7).to_le_bytes());
        let tile = TerrainTile::parse(&bytes).unwrap();
        let world = |cell: f32| -cell * GRID_SIZE / MAP_RESOLUTION;
        assert_eq!(
            tile.height(world(3.5), world(6.5)),
            Err(NavigationError::MissingNavigationData)
        );
        assert_eq!(tile.height(world(6.5), world(3.5)), Ok(42.0));
    }

    #[test]
    fn flat_azerothcore_tile_returns_ground_height() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("wow-nav-terrain-{unique}"));
        std::fs::create_dir_all(&root).unwrap();
        let bytes = flat_tile();
        let path = map_tile_path(&root, 1, 0.0, 0.0).unwrap();
        std::fs::write(&path, bytes).unwrap();
        let terrain = TerrainSampler::new(&root).unwrap();
        assert_eq!(terrain.ground_height(1, 0.0, 0.0).unwrap(), 42.0);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            terrain.ground_height(1, 0.0, 0.0),
            Err(NavigationError::MissingNavigationData)
        );
        let mut updated = flat_tile();
        updated[52..56].copy_from_slice(&44.0_f32.to_le_bytes());
        updated[56..60].copy_from_slice(&44.0_f32.to_le_bytes());
        std::fs::write(&path, updated).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(120)),
            )
            .unwrap();
        assert_eq!(terrain.ground_height(1, 0.0, 0.0).unwrap(), 44.0);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn vector_readers_share_bounds_and_keep_float_validation() {
        assert_eq!(
            read_u16_vec(&[0x34, 0x12, 0x78, 0x56], 0, 2).unwrap(),
            vec![0x1234, 0x5678]
        );
        assert!(read_u16_vec(&[0x34, 0x12, 0x78], 0, 2).is_err());
        assert_eq!(
            read_f32_vec(&1.5f32.to_le_bytes(), 0, 1).unwrap(),
            vec![1.5]
        );
        assert!(read_f32_vec(&f32::INFINITY.to_le_bytes(), 0, 1).is_err());
    }
}
