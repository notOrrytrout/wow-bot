//! Stock template rank is static reference knowledge, not a live combat observation.

/// Rank from the reviewed AzerothCore creature template, as defined by
/// CreatureEliteType in SharedDefines.h. The source's unknown rank (5) is
/// represented by the absence of a known rank.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreatureRank {
    Normal,
    Elite,
    RareElite,
    WorldBoss,
    Rare,
}

/// Sorted, disjoint inclusive intervals of template entries with equal known rank.
const RANKS: &[(u32, u32, u8)] = include!("../../data/world-knowledge/creature-ranks.rs");

/// Look up stock rank by exact template entry. A missing template or
/// unsupported rank remains unknown. Private server overrides may differ.
pub fn creature_rank(entry: u32) -> Option<CreatureRank> {
    let i = RANKS.partition_point(|&(_, end, _)| end < entry);
    let &(start, _, rank) = RANKS.get(i)?;
    if entry < start {
        return None;
    }
    match rank {
        0 => Some(CreatureRank::Normal),
        1 => Some(CreatureRank::Elite),
        2 => Some(CreatureRank::RareElite),
        3 => Some(CreatureRank::WorldBoss),
        4 => Some(CreatureRank::Rare),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranks_known_and_unknown() {
        for (entry, expected) in [
            (6, Some(CreatureRank::Normal)),
            (193, Some(CreatureRank::Elite)),
            (601, Some(CreatureRank::RareElite)),
            (929, Some(CreatureRank::WorldBoss)),
            (61, Some(CreatureRank::Rare)),
            (19833, None), // Source rank 5
            (0, None),
            (2, None), // Gap within the catalog
            (u32::MAX, None),
        ] {
            assert_eq!(creature_rank(entry), expected, "template {entry}");
        }
    }

    #[test]
    fn intervals_are_disjoint_and_source_matches_world_catalog() {
        assert!(RANKS.windows(2).all(|w| w[0].1 < w[1].0));
        assert!(
            RANKS
                .iter()
                .all(|&(start, end, rank)| start > 0 && start <= end && rank <= 4)
        );
        assert_eq!(
            RANKS
                .iter()
                .map(|&(start, end, _)| end - start + 1)
                .sum::<u32>(),
            29_927
        );
        let source = &crate::world_knowledge::embedded_azerothcore_catalog()
            .provenance
            .world_data
            .files["creature_template.sql"];
        let generated = include_str!("../../data/world-knowledge/creature-ranks.rs");
        assert!(generated.lines().next().unwrap().contains(source));
    }
}
