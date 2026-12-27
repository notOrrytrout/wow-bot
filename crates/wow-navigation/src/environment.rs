//! Local static area evidence. Not a server outdoors observation or an
//! independent movement authorization. Missing coverage remains unknown.
use crate::{
    terrain::{AssetIdentity, asset_identity},
    vmap::{AreaFloorProbe, FLOOR_MATCH_YARDS},
};
use serde::Deserialize;
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};
use wow_domain::WorldPosition;

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalEnvironment {
    Indoor,
    Outdoor,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentSource {
    TerrainArea,
    WmoGroup,
    Unknown,
}

#[derive(Clone, Debug, Deserialize)]
pub struct EnvironmentTables {
    // The generator validates uniqueness and sorts these compact tables.
    areas: Vec<[u32; 2]>,
    wmo_overrides: Vec<[i32; 4]>,
}
impl EnvironmentTables {
    fn terrain(&self, area: u16) -> Option<LocalEnvironment> {
        let index = self
            .areas
            .binary_search_by_key(&u32::from(area), |row| row[0])
            .ok()?;
        // Match the deployed server's AreaTable INSIDE/OUTSIDE flags.
        Some(if self.areas[index][1] & 0x0600_0000 == 0x0200_0000 {
            LocalEnvironment::Indoor
        } else {
            LocalEnvironment::Outdoor
        })
    }
    pub(crate) fn wmo(&self, area: crate::vmap::WmoArea) -> LocalEnvironment {
        let key = [area.root_id, area.adt_id, area.group_id];
        let override_flags = self
            .wmo_overrides
            .binary_search_by_key(&key, |row| [row[0], row[1], row[2]])
            .ok()
            .map_or(0, |i| self.wmo_overrides[i][3]);
        if override_flags & 4 != 0 || (override_flags & 2 == 0 && area.flags & 8 != 0) {
            LocalEnvironment::Outdoor
        } else {
            LocalEnvironment::Indoor
        }
    }
}

#[derive(Clone, Debug)]
pub struct LocalEnvironmentEvidence {
    pub environment: LocalEnvironment,
    pub source: EnvironmentSource,
    pub(crate) placement: Option<crate::vmap::WmoPlacementIdentity>,
    origin: WorldPosition,
    sampled_at: Instant,
    assets: Vec<(PathBuf, AssetIdentity)>,
}
impl LocalEnvironmentEvidence {
    pub fn is_fresh(&self, now: Instant, position: WorldPosition) -> bool {
        self.environment != LocalEnvironment::Unknown
            && now
                .checked_duration_since(self.sampled_at)
                .is_some_and(|age| age <= Duration::from_secs(1))
            && position.map == self.origin.map
            && position.point.distance(self.origin.point) <= 0.75
            && self
                .assets
                .iter()
                .all(|(path, identity)| asset_identity(path) == Some(*identity))
    }
    pub(crate) fn assess(
        tables: &EnvironmentTables,
        origin: WorldPosition,
        at: Instant,
        terrain: Option<(u16, f32, PathBuf, AssetIdentity)>,
        wmo: Option<AreaFloorProbe>,
    ) -> Self {
        let unknown = Self {
            environment: LocalEnvironment::Unknown,
            source: EnvironmentSource::Unknown,
            placement: None,
            origin,
            sampled_at: at,
            assets: vec![],
        };
        let Some(wmo) = wmo else { return unknown };
        let mut assets = wmo.assets;
        let placement = wmo.placement;
        if let Some((height, area)) = wmo.contact {
            // A positively identified interior floor is negative evidence even
            // if terrain under the structure is missing. An outdoor decision
            // must also rule out an ambiguous competing terrain floor.
            let environment = tables.wmo(area);
            if environment == LocalEnvironment::Indoor {
                return Self {
                    environment,
                    source: EnvironmentSource::WmoGroup,
                    placement,
                    origin,
                    sampled_at: at,
                    assets,
                };
            }
            let Some((terrain_id, terrain_height, path, id)) = terrain else {
                return unknown;
            };
            assets.push((path, id));
            let terrain_delta = (terrain_height - origin.point.z).abs();
            if (height - origin.point.z).abs() > FLOOR_MATCH_YARDS
                || (terrain_delta <= FLOOR_MATCH_YARDS
                    && tables.terrain(terrain_id) != Some(LocalEnvironment::Outdoor))
            {
                return unknown;
            }
            return Self {
                environment,
                source: EnvironmentSource::WmoGroup,
                placement,
                origin,
                sampled_at: at,
                assets,
            };
        }
        let Some((area, height, path, id)) = terrain else {
            return unknown;
        };
        if (height - origin.point.z).abs() > FLOOR_MATCH_YARDS {
            return unknown;
        }
        let Some(environment) = tables.terrain(area) else {
            return unknown;
        };
        assets.push((path, id));
        Self {
            environment,
            source: EnvironmentSource::TerrainArea,
            placement: None,
            origin,
            sampled_at: at,
            assets,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::Vec3;
    #[test]
    fn local_environment_requires_coverage_honors_group_override_and_invalidates_assets() {
        let tables = EnvironmentTables {
            areas: vec![[1, 0], [2, 0x0200_0000]],
            wmo_overrides: vec![[3, 4, 5, 2], [3, 4, 6, 4]],
        };
        let origin = WorldPosition {
            map: 0,
            point: Vec3::new(0., 0., 42.),
            orientation: 0.,
        };
        let now = Instant::now();
        let path = std::env::temp_dir().join(format!("wow-area-evidence-{}", std::process::id()));
        std::fs::write(&path, b"area").unwrap();
        let identity = asset_identity(&path).unwrap();
        let terrain = || Some((1, 42., path.clone(), identity));
        let probe = |contact| {
            Some(AreaFloorProbe {
                placement: None,
                contact,
                assets: vec![(path.clone(), identity)],
            })
        };
        let unknown = LocalEnvironmentEvidence::assess(&tables, origin, now, terrain(), None);
        assert_eq!(unknown.environment, LocalEnvironment::Unknown);
        let outside =
            LocalEnvironmentEvidence::assess(&tables, origin, now, terrain(), probe(None));
        assert_eq!(outside.environment, LocalEnvironment::Outdoor);
        assert!(outside.is_fresh(now, origin));
        let inside = LocalEnvironmentEvidence::assess(
            &tables,
            origin,
            now,
            terrain(),
            probe(Some((
                42.,
                crate::vmap::WmoArea {
                    root_id: 3,
                    adt_id: 4,
                    group_id: 5,
                    flags: 8,
                },
            ))),
        );
        assert_eq!(inside.environment, LocalEnvironment::Indoor);
        let override_outside = LocalEnvironmentEvidence::assess(
            &tables,
            origin,
            now,
            terrain(),
            probe(Some((
                42.,
                crate::vmap::WmoArea {
                    root_id: 3,
                    adt_id: 4,
                    group_id: 6,
                    flags: 0,
                },
            ))),
        );
        assert_eq!(override_outside.environment, LocalEnvironment::Outdoor);
        assert!(!outside.is_fresh(now + Duration::from_secs(2), origin));
        assert!(!outside.is_fresh(now, WorldPosition { map: 1, ..origin }));
        assert!(!outside.is_fresh(
            now,
            WorldPosition {
                point: Vec3::new(2., 0., 42.),
                ..origin
            }
        ));
        std::fs::write(&path, b"changed evidence").unwrap();
        assert!(!outside.is_fresh(now, origin));
        std::fs::remove_file(path).unwrap();
    }
}
