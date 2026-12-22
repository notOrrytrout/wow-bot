//! Deterministic talent planning and offline confirmation; no live dispatch.
use std::collections::BTreeMap;
use wow_domain::EntityId;
use wow_state::capabilities::TalentRank;

#[derive(Clone, Copy, Debug)]
pub struct TalentDefinition {
    pub class: u8,
    pub tree: u8,
    /// Zero-based tier; each earlier tier requires five invested points.
    pub tier: u8,
    pub max_points: u8,
    /// Required talent ID and one-based points in that talent.
    pub prerequisite: Option<(u32, u8)>,
}

/// Stock, reviewed build 12340 metadata. A custom realm must supply its own
/// explicitly reviewed compatible catalog instead of assuming stock rules.
pub fn stock_catalog() -> &'static BTreeMap<u32, TalentDefinition> {
    use std::sync::OnceLock;
    static CATALOG: OnceLock<BTreeMap<u32, TalentDefinition>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        wow_state::talents::reviewed_talents()
            .iter()
            .map(|(&id, row)| {
                (
                    id,
                    TalentDefinition {
                        class: row.class_id,
                        tree: row.tree,
                        tier: row.tier,
                        max_points: row.max_points,
                        prerequisite: row.prerequisite.filter(|(dependency, _)| {
                            !row.stock_dangling_prerequisite
                                || wow_state::talents::reviewed_talents().contains_key(dependency)
                        }),
                    },
                )
            })
            .collect()
    })
}

#[derive(Debug, serde::Deserialize)]
pub struct HistoricalBuild {
    pub class_id: u8,
    pub specialization: u8,
    pub name: String,
    pub targets: Vec<(u32, u8)>,
    /// Nonempty for historical builds with required talents absent in this DBC.
    pub missing_prerequisite_for: Vec<u32>,
}

/// Historical choices are available to diagnostics; only reviewed complete
/// builds are exposed as stock planning inputs.
pub fn historical_builds() -> &'static [HistoricalBuild] {
    use std::sync::OnceLock;
    #[derive(serde::Deserialize)]
    struct Builds {
        format_version: u32,
        builds: Vec<HistoricalBuild>,
    }
    static BUILDS: OnceLock<Vec<HistoricalBuild>> = OnceLock::new();
    BUILDS.get_or_init(|| {
        let reviewed: Builds =
            serde_json::from_str(include_str!("../data/stock-talent-builds.json"))
                .expect("checked-in historical talent builds");
        assert_eq!(reviewed.format_version, 1);
        reviewed.builds
    })
}

pub fn reviewed_build(class: u8, specialization: u8) -> Option<&'static HistoricalBuild> {
    historical_builds().iter().find(|build| {
        build.class_id == class
            && build.specialization == specialization
            && build.missing_prerequisite_for.is_empty()
    })
}

pub fn stock_build(class: u8, specialization: u8) -> Option<&'static [(u32, u8)]> {
    reviewed_build(class, specialization).map(|build| build.targets.as_slice())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TalentScope {
    pub character: EntityId,
    /// Identity of the current world session, supplied by the caller.
    pub session: u64,
    pub class: u8,
    pub group: u8,
}

#[derive(Clone, Copy)]
pub struct TalentEvidence<'a> {
    pub scope: TalentScope,
    /// Monotonic revision of the talent observation in this session.
    pub revision: u64,
    pub level: u16,
    pub group_count: u8,
    /// None is unknown, not zero. This must be server-reported.
    pub free_points: Option<u32>,
    /// None is unavailable, Some(empty) is a known empty build.
    pub ranks: Option<&'a [TalentRank]>,
}

/// Read current active-group evidence without manufacturing a point count or
/// accepting a snapshot from a different character or world session.
pub fn talent_evidence(state: &wow_state::AuthoritativeState) -> Option<TalentEvidence<'_>> {
    if !state.session.in_world || state.desync.suspect {
        return None;
    }
    let capability = &state.capabilities;
    let seen = capability.talent_observation?;
    let world_entry = state.session.world_entry_revision?;
    if state.session.character_guid != Some(seen.character.0)
        || seen.world_entry_revision != world_entry
        || seen.observation_revision < world_entry
        || seen.observation_revision > state.revision
    {
        return None;
    }
    let level = state
        .entities
        .0
        .get(&seen.character)?
        .level?
        .try_into()
        .ok()?;
    let evidence = TalentEvidence {
        scope: TalentScope {
            character: seen.character,
            session: world_entry.get(),
            class: capability.class_id?,
            group: capability.active_talent_group?,
        },
        revision: seen.observation_revision.get(),
        level,
        group_count: capability.talent_group_count?,
        free_points: capability.unspent_talent_points,
        ranks: Some(&capability.active_talents),
    };
    ranked(evidence)?;
    Some(evidence)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TalentGate {
    pub enabled: bool,
    pub permitted: bool,
    pub alive_and_idle: bool,
    pub pending: bool,
    pub backing_off: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TalentPoint {
    pub talent_id: u32,
    /// The next rank requested on the wire would be zero-based.
    pub requested_rank: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TalentBlocked {
    Disabled,
    NotPermitted,
    Busy,
    Pending,
    Backoff,
    UnknownState,
    LevelTooLow,
    NoPoints,
    InvalidCatalog,
    InvalidBuild,
    ConflictingBuild,
    NoEligiblePoint,
}

fn ranked(evidence: TalentEvidence<'_>) -> Option<BTreeMap<u32, u8>> {
    if evidence.scope.character.0 == 0
        || evidence.scope.class == 0
        || evidence.level == 0
        || !(1..=2).contains(&evidence.group_count)
        || evidence.scope.group >= evidence.group_count
    {
        return None;
    }
    let mut ranks = BTreeMap::new();
    for rank in evidence.ranks? {
        if rank.talent_id == 0
            || rank.rank >= 5
            || ranks.insert(rank.talent_id, rank.rank + 1).is_some()
        {
            return None;
        }
    }
    Some(ranks)
}

fn definition(
    catalog: &BTreeMap<u32, TalentDefinition>,
    id: u32,
    class: u8,
) -> Result<&TalentDefinition, TalentBlocked> {
    let def = catalog.get(&id).ok_or(TalentBlocked::InvalidCatalog)?;
    if def.class != class || def.tree >= 3 || def.tier > 10 || !(1..=5).contains(&def.max_points) {
        return Err(TalentBlocked::InvalidCatalog);
    }
    if let Some((prerequisite, points)) = def.prerequisite {
        let required = catalog
            .get(&prerequisite)
            .ok_or(TalentBlocked::InvalidCatalog)?;
        if prerequisite == id
            || required.class != class
            || required.tree != def.tree
            || required.tier > def.tier
            || !(1..=5).contains(&required.max_points)
            || points == 0
            || points > required.max_points
        {
            return Err(TalentBlocked::InvalidCatalog);
        }
    }
    Ok(def)
}

/// Select the first eligible point in a reviewed build's explicit order.
/// Existing player choices outside that build are never overwritten.
pub fn next_point(
    evidence: TalentEvidence<'_>,
    gate: TalentGate,
    catalog: &BTreeMap<u32, TalentDefinition>,
    targets: &[(u32, u8)],
) -> Result<TalentPoint, TalentBlocked> {
    if !gate.enabled {
        return Err(TalentBlocked::Disabled);
    }
    if !gate.permitted {
        return Err(TalentBlocked::NotPermitted);
    }
    if !gate.alive_and_idle {
        return Err(TalentBlocked::Busy);
    }
    if gate.pending {
        return Err(TalentBlocked::Pending);
    }
    if gate.backing_off {
        return Err(TalentBlocked::Backoff);
    }
    let ranks = ranked(evidence).ok_or(TalentBlocked::UnknownState)?;
    // Stock characters do not unlock talents before level 10. The talent
    // packet can arrive before the corresponding unit level update.
    if evidence.level < 10 {
        return Err(TalentBlocked::LevelTooLow);
    }
    if evidence.free_points.ok_or(TalentBlocked::UnknownState)? == 0 {
        return Err(TalentBlocked::NoPoints);
    }
    let class = evidence.scope.class;
    let mut build = BTreeMap::new();
    for &(id, target) in targets {
        let def = definition(catalog, id, class)?;
        if target == 0 || target > def.max_points || build.insert(id, target).is_some() {
            return Err(TalentBlocked::InvalidBuild);
        }
    }
    let mut points = [[0u64; 11]; 3];
    for (&id, &learned) in &ranks {
        let def = definition(catalog, id, class)?;
        if learned > def.max_points {
            return Err(TalentBlocked::UnknownState);
        }
        if build.get(&id).is_none_or(|&target| learned > target) {
            return Err(TalentBlocked::ConflictingBuild);
        }
        points[usize::from(def.tree)][usize::from(def.tier)] += u64::from(learned);
    }
    for &(id, target) in targets {
        let def = &catalog[&id];
        let learned = ranks.get(&id).copied().unwrap_or(0);
        if learned >= target {
            continue;
        }
        let earlier: u64 = points[usize::from(def.tree)][..usize::from(def.tier)]
            .iter()
            .sum();
        if earlier < u64::from(def.tier) * 5 {
            continue;
        }
        if def
            .prerequisite
            .is_some_and(|(required, needed)| ranks.get(&required).copied().unwrap_or(0) < needed)
        {
            continue;
        }
        return Ok(TalentPoint {
            talent_id: id,
            requested_rank: learned,
        });
    }
    Err(TalentBlocked::NoEligiblePoint)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TalentConfirmation {
    Waiting,
    Confirmed,
    /// A switch, reset, or concurrent learning makes this request obsolete.
    Cancelled,
}

/// A dispatch result is deliberately not input. Confirm only a newer,
/// same-scope observation with exactly the expected rank and one point spent.
pub fn confirm_point(
    before: TalentEvidence<'_>,
    after: TalentEvidence<'_>,
    point: TalentPoint,
) -> TalentConfirmation {
    if before.scope != after.scope {
        return TalentConfirmation::Cancelled;
    }
    if after.revision <= before.revision {
        return TalentConfirmation::Waiting;
    }
    let (Some(mut old), Some(new), Some(free), Some(remaining)) = (
        ranked(before),
        ranked(after),
        before.free_points,
        after.free_points,
    ) else {
        return TalentConfirmation::Waiting;
    };
    if free == remaining && old == new {
        return TalentConfirmation::Waiting;
    }
    if free.checked_sub(1) != Some(remaining)
        || old.get(&point.talent_id).copied().unwrap_or(0) != point.requested_rank
        || point.requested_rank >= 5
    {
        return TalentConfirmation::Cancelled;
    }
    old.insert(point.talent_id, point.requested_rank + 1);
    if old == new {
        TalentConfirmation::Confirmed
    } else {
        TalentConfirmation::Cancelled
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GATE: TalentGate = TalentGate {
        enabled: true,
        permitted: true,
        alive_and_idle: true,
        pending: false,
        backing_off: false,
    };

    fn evidence(ranks: &[TalentRank], points: Option<u32>) -> TalentEvidence<'_> {
        TalentEvidence {
            scope: TalentScope {
                character: EntityId(7),
                session: 1,
                class: 1,
                group: 0,
            },
            revision: 1,
            level: 50,
            group_count: 2,
            free_points: points,
            ranks: Some(ranks),
        }
    }

    #[test]
    fn selects_earlier_tier_and_requires_prerequisite_and_authority() {
        let entry = TalentDefinition {
            class: 1,
            tree: 0,
            tier: 0,
            max_points: 5,
            prerequisite: None,
        };
        let catalog = BTreeMap::from([
            (10, entry),
            (11, entry),
            (
                20,
                TalentDefinition {
                    tier: 1,
                    prerequisite: Some((10, 3)),
                    ..entry
                },
            ),
        ]);
        let build = [(20, 1), (10, 5), (11, 5)];
        let ranks = [
            TalentRank {
                talent_id: 11,
                rank: 4,
            },
            TalentRank {
                talent_id: 10,
                rank: 1,
            },
        ];
        assert_eq!(
            next_point(evidence(&ranks, None), GATE, &catalog, &build),
            Err(TalentBlocked::UnknownState)
        );
        assert_eq!(
            next_point(
                evidence(&ranks, Some(1)),
                TalentGate {
                    pending: true,
                    ..GATE
                },
                &catalog,
                &build
            ),
            Err(TalentBlocked::Pending)
        );
        assert_eq!(
            next_point(evidence(&ranks, Some(1)), GATE, &catalog, &build),
            Ok(TalentPoint {
                talent_id: 10,
                requested_rank: 2
            })
        );
        let ranks = [
            ranks[0],
            TalentRank {
                talent_id: 10,
                rank: 2,
            },
        ];
        assert_eq!(
            next_point(evidence(&ranks, Some(1)), GATE, &catalog, &build),
            Ok(TalentPoint {
                talent_id: 20,
                requested_rank: 0
            })
        );
        assert_eq!(
            next_point(evidence(&ranks, Some(1)), GATE, &catalog, &build[..2]),
            Err(TalentBlocked::ConflictingBuild)
        );
        assert_eq!(
            next_point(
                evidence(&[ranks[0], ranks[0]], Some(1)),
                GATE,
                &catalog,
                &build
            ),
            Err(TalentBlocked::UnknownState)
        );
    }

    #[test]
    fn confirmation_requires_new_rank_and_point_count_in_same_scope() {
        let before = evidence(&[], Some(2));
        let point = TalentPoint {
            talent_id: 10,
            requested_rank: 0,
        };
        let learned = [TalentRank {
            talent_id: 10,
            rank: 0,
        }];
        let after = evidence(&learned, Some(1));
        assert_eq!(
            confirm_point(before, after, point),
            TalentConfirmation::Waiting
        );
        assert_eq!(
            confirm_point(
                before,
                TalentEvidence {
                    revision: 2,
                    ..after
                },
                point
            ),
            TalentConfirmation::Confirmed
        );
        assert_eq!(
            confirm_point(
                before,
                TalentEvidence {
                    revision: 2,
                    free_points: Some(2),
                    ..after
                },
                point
            ),
            TalentConfirmation::Cancelled
        );
        let mut switched = after;
        switched.scope.group = 1;
        assert_eq!(
            confirm_point(before, switched, point),
            TalentConfirmation::Cancelled
        );
    }

    #[test]
    fn stock_catalog_ignores_only_reviewed_missing_links_and_preserves_real_ones() {
        let raw = wow_state::talents::reviewed_talents();
        let stock = stock_catalog();
        let exceptions: Vec<_> = raw
            .iter()
            .filter(|(_, row)| row.stock_dangling_prerequisite)
            .map(|(&id, row)| (id, row.prerequisite.unwrap()))
            .collect();
        assert_eq!(exceptions, [(1756, (1409, 1)), (1993, (1994, 1))]);
        for (id, prerequisite) in exceptions {
            assert!(!raw.contains_key(&prerequisite.0));
            assert_eq!(stock[&id].prerequisite, None);
        }
        assert_eq!(stock[&1402].prerequisite, Some((1411, 5)));
        assert_eq!(stock[&2223].prerequisite, Some((2042, 5)));
        let mut unreviewed = stock.clone();
        unreviewed.get_mut(&1756).unwrap().prerequisite = Some((1409, 1));
        let mut seen = evidence(&[], Some(71));
        seen.scope.class = 2;
        assert_eq!(
            next_point(seen, GATE, &unreviewed, stock_build(2, 2).unwrap()),
            Err(TalentBlocked::InvalidCatalog)
        );
    }

    #[test]
    fn all_historical_builds_are_reviewed_and_spend_all_71_points() {
        assert_eq!(historical_builds().len(), 30);
        let catalog = stock_catalog();
        let mut eligible = 0;
        for historical in historical_builds() {
            let build = stock_build(historical.class_id, historical.specialization)
                .expect("all historical builds are reviewed");
            eligible += 1;
            let mut ranks: Vec<TalentRank> = Vec::new();
            for level in 10..=80 {
                let points = 81 - u32::from(level);
                let baseline = ranks.clone();
                // The simulation supplies one observed new point per level, not
                // a level-derived point count in the planner.
                let mut seen = evidence(&baseline, Some(1));
                seen.level = level;
                seen.revision = u64::from(level) * 2;
                seen.scope.class = historical.class_id;
                let point = next_point(seen, GATE, catalog, build).unwrap_or_else(|why| {
                    panic!(
                        "class {}, tree {}, remaining {points}: {why:?}",
                        historical.class_id, historical.specialization
                    )
                });
                let raw = wow_state::talents::reviewed_talents();
                let row = &raw[&point.talent_id];
                assert_eq!(row.class_id, historical.class_id);
                let spent_in_tree: u32 = ranks
                    .iter()
                    .filter(|rank| raw[&rank.talent_id].tree == row.tree)
                    .map(|rank| u32::from(rank.rank) + 1)
                    .sum();
                assert!(spent_in_tree >= u32::from(row.tier) * 5);
                let old_rank = ranks
                    .iter()
                    .find(|rank| rank.talent_id == point.talent_id)
                    .map_or(0, |rank| rank.rank + 1);
                assert_eq!(point.requested_rank, old_rank);
                assert!(point.requested_rank < row.max_points);
                if let Some((required, required_points)) = row.prerequisite
                    && raw.contains_key(&required)
                {
                    assert!(
                        ranks
                            .iter()
                            .any(|rank| rank.talent_id == required
                                && rank.rank + 1 >= required_points)
                    );
                }
                if points == 71 {
                    assert_eq!(catalog[&point.talent_id].tree, historical.specialization);
                }
                if let Some(rank) = ranks
                    .iter_mut()
                    .find(|rank| rank.talent_id == point.talent_id)
                {
                    rank.rank = point.requested_rank;
                } else {
                    ranks.push(TalentRank {
                        talent_id: point.talent_id,
                        rank: point.requested_rank,
                    });
                }
                let after = TalentEvidence {
                    ranks: Some(&ranks),
                    free_points: Some(0),
                    revision: seen.revision + 1,
                    ..seen
                };
                assert_eq!(
                    confirm_point(seen, after, point),
                    TalentConfirmation::Confirmed
                );
                assert_eq!(
                    wow_state::talents::active_tree(Some(historical.class_id), &ranks),
                    Some(historical.specialization),
                    "class {}, tree {}, level {level}: observed ranks must keep their specialization",
                    historical.class_id,
                    historical.specialization,
                );
            }
            assert_eq!(
                ranks
                    .iter()
                    .map(|rank| (rank.talent_id, rank.rank + 1))
                    .collect::<BTreeMap<_, _>>(),
                build.iter().copied().collect::<BTreeMap<_, _>>()
            );
            assert_eq!(
                ranks
                    .iter()
                    .map(|rank| u32::from(rank.rank) + 1)
                    .sum::<u32>(),
                71
            );
        }
        assert_eq!(eligible, 30);
    }

    #[test]
    fn state_bridge_rejects_cross_session_provenance_and_preserves_unknown_points() {
        use wow_state::{AuthoritativeState, ProtocolObservation, reduce};
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: 7,
                position: None,
            },
        );
        reduce(&mut state, ProtocolObservation::PlayerClass { class_id: 1 });
        reduce(
            &mut state,
            ProtocolObservation::PlayerTalents {
                unspent_points: None,
                groups: None,
                group_count: Some(1),
                active_group: Some(0),
                talents: vec![],
                glyph_properties: Some(vec![]),
            },
        );
        state.entities.0.insert(
            EntityId(7),
            wow_state::entities::EntityState {
                id: EntityId(7),
                level: Some(10),
                ..Default::default()
            },
        );
        assert_eq!(talent_evidence(&state).unwrap().free_points, None);
        state.session.world_entry_revision = Some(state.revision.next());
        assert!(talent_evidence(&state).is_none());
        assert_eq!(reviewed_build(1, 2).unwrap().name, "Protection");
        assert_eq!(reviewed_build(2, 2).unwrap().name, "Retribution");
    }
}
