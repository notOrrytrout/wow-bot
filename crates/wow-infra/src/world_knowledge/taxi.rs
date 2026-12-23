//! Direct same-map routes extracted from the supplied local 3.3.5a DBC files.
//! Static knowledge is not permission: the server menu must establish both nodes.
use serde::Deserialize;
use std::{collections::BTreeMap, sync::OnceLock};
use wow_domain::{Vec3, WorldPosition};

#[derive(Deserialize)]
struct TaxiData {
    nodes: Vec<(u32, u32, f32, f32, f32)>,
    paths: Vec<(u32, u32, u32)>,
}
#[derive(Default)]
pub struct TaxiCatalog {
    nodes: BTreeMap<u32, WorldPosition>,
    paths: BTreeMap<(u32, u32), u32>,
}
impl TaxiCatalog {
    pub fn node(&self, id: u32) -> Option<WorldPosition> {
        self.nodes.get(&id).copied()
    }
    pub fn fare(&self, from: u32, to: u32) -> Option<u32> {
        self.paths.get(&(from, to)).copied()
    }
}
pub fn direct_taxi_catalog() -> &'static TaxiCatalog {
    static CATALOG: OnceLock<TaxiCatalog> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let data: TaxiData =
            serde_json::from_str(include_str!("../../data/world-knowledge/taxi-direct.json"))
                .expect("validated embedded taxi data");
        TaxiCatalog {
            nodes: data
                .nodes
                .into_iter()
                .map(|(id, map, x, y, z)| {
                    (
                        id,
                        WorldPosition {
                            map,
                            point: Vec3::new(x, y, z),
                            orientation: 0.0,
                        },
                    )
                })
                .collect(),
            paths: data
                .paths
                .into_iter()
                .map(|(from, to, fare)| ((from, to), fare))
                .collect(),
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn embedded_routes_are_same_map() {
        let c = direct_taxi_catalog();
        assert!(!c.paths.is_empty());
        for (a, b) in c.paths.keys() {
            assert_eq!(c.node(*a).unwrap().map, c.node(*b).unwrap().map);
        }
    }
}
