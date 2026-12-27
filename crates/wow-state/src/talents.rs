use crate::capabilities::TalentRank;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

#[derive(Clone, Copy, Debug, Deserialize)]
pub struct TalentLocation {
    pub class_id: u8,
    pub tree: u8,
    pub tier: u8,
    pub column: u8,
    pub max_points: u8,
    /// Raw Talent.dbc link, retained even when the stock server cannot resolve it.
    pub prerequisite: Option<(u32, u8)>,
    #[serde(default)]
    pub stock_dangling_prerequisite: bool,
}

#[derive(Deserialize)]
struct TalentTreeCatalog {
    format_version: u32,
    talents: BTreeMap<u32, TalentLocation>,
}

static TALENT_TREES: OnceLock<TalentTreeCatalog> = OnceLock::new();

fn catalog() -> &'static TalentTreeCatalog {
    TALENT_TREES.get_or_init(|| {
        let catalog: TalentTreeCatalog =
            serde_json::from_str(include_str!("../data/wotlk-talent-trees.json"))
                .expect("generated WotLK talent tree catalog");
        assert_eq!(catalog.format_version, 2);
        catalog
    })
}

/// Reviewed class talent definitions derived from stock build 12340 DBC.
pub fn reviewed_talents() -> &'static BTreeMap<u32, TalentLocation> {
    &catalog().talents
}

/// Count trees only when all invested ranks have reviewed, valid metadata.
pub fn tree_points(class_id: Option<u8>, talents: &[TalentRank]) -> Option<[u32; 3]> {
    let class_id = class_id?;
    if talents.is_empty() {
        return None;
    }
    let definitions = &catalog().talents;
    let mut points = [0u32; 3];
    let mut seen = BTreeSet::new();
    for talent in talents {
        if !seen.insert(talent.talent_id) {
            return None;
        }
        let location = definitions.get(&talent.talent_id)?;
        if location.class_id != class_id || location.tree >= 3 || talent.rank >= location.max_points
        {
            return None;
        }
        points[location.tree as usize] += u32::from(talent.rank) + 1;
    }
    Some(points)
}

/// Resolve the active talent tree only when one tree has a unique highest point count.
pub fn active_tree(class_id: Option<u8>, talents: &[TalentRank]) -> Option<u8> {
    let points = tree_points(class_id, talents)?;
    let highest = *points.iter().max()?;
    if highest == 0 || points.iter().filter(|points| **points == highest).count() != 1 {
        return None;
    }
    points
        .iter()
        .position(|points| *points == highest)
        .map(|tree| tree as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_talent_rows_do_not_create_a_false_specialization() {
        let rank = TalentRank {
            talent_id: 74,
            rank: 0,
        };
        assert_eq!(active_tree(Some(8), &[rank, rank]), None);
    }

    #[test]
    fn resolves_a_unique_tree_and_rejects_unknown_or_ambiguous_data() {
        assert_eq!(
            active_tree(
                Some(8),
                &[
                    TalentRank {
                        talent_id: 74,
                        rank: 1,
                    },
                    TalentRank {
                        talent_id: 27,
                        rank: 0,
                    },
                ]
            ),
            Some(0)
        );
        assert_eq!(
            active_tree(
                Some(8),
                &[
                    TalentRank {
                        talent_id: 74,
                        rank: 0,
                    },
                    TalentRank {
                        talent_id: 27,
                        rank: 0,
                    },
                ]
            ),
            None
        );
        assert_eq!(
            active_tree(
                Some(8),
                &[TalentRank {
                    talent_id: u32::MAX,
                    rank: 0,
                }]
            ),
            None
        );
        assert_eq!(
            active_tree(
                Some(5),
                &[TalentRank {
                    talent_id: 74,
                    rank: 4,
                }]
            ),
            None
        );
    }
}
