use super::static_hints;
use std::collections::{BTreeMap, BTreeSet};
use wow_domain::{EntityId, Vec3, WorldPosition};
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState},
    quests::{QuestDefinition, QuestTargetKind},
};

#[derive(Clone, Debug, PartialEq)]
pub enum ObjectiveResolution {
    GroundedCreature {
        objective: usize,
        target: EntityId,
    },
    GroundedGameObject {
        objective: usize,
        target: EntityId,
    },
    GroundedControlledSpell {
        objective: usize,
        target: EntityId,
        spell: u32,
    },
    GroundedQuestSpell {
        objective: usize,
        target: EntityId,
        spell: u32,
        name: &'static str,
    },
    QuestSpellUnavailable {
        objective: usize,
        target: EntityId,
        name: &'static str,
    },
    GroundedScriptedItemUse {
        objective: usize,
        target: EntityId,
        item: u32,
        spell: u32,
        cast_count: u8,
    },
    GroundedQuestTool {
        target: EntityId,
        activation_spell: Option<u32>,
    },
    QuestToolSearch {
        destination: WorldPosition,
    },
    GroundedItemCreature {
        item: u32,
        target: EntityId,
        dead: bool,
    },
    GroundedItemGameObject {
        item: u32,
        target: EntityId,
    },
    SearchArea {
        objective: usize,
        destination: WorldPosition,
        alternatives: Vec<WorldPosition>,
        source: &'static str,
    },
    ItemCollection {
        item: u32,
        required: u32,
        current: u32,
        destinations: Vec<WorldPosition>,
    },
    WaitingForDefinition,
    NoSupportedObjective,
}

/// Status of authoritative item-template metadata for a grounded quest item rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemUseMetadataStatus {
    Missing,
    Matches,
    Mismatch { observed_spell: u32 },
}

/// Check that the live item template still describes the item-use spell captured by
/// the quest rule. Possession alone cannot authorize an item-use action.
pub fn item_use_metadata_status(
    snapshot: &Snapshot,
    item: u32,
    expected_spell: u32,
) -> ItemUseMetadataStatus {
    match snapshot.state.inventory.item_metadata.get(&item) {
        None => ItemUseMetadataStatus::Missing,
        Some(metadata) if metadata.use_spell_id == expected_spell => ItemUseMetadataStatus::Matches,
        Some(metadata) => ItemUseMetadataStatus::Mismatch {
            observed_spell: metadata.use_spell_id,
        },
    }
}

/// A zero entity ID represents a deferred entire objective, not a live target.
/// A real entity ID retains the existing per-target exclusion. The special slot
/// MAX with a zero ID defers quest-tool setup only, not all collection items.
fn objective_deferred(excluded: &BTreeSet<(usize, EntityId)>, slot: usize) -> bool {
    slot != usize::MAX && excluded.contains(&(slot, EntityId(0)))
}

/// Rank observed sources by distinct eligible quests, distance, then stable ID.
pub fn shared_source(
    state: &wow_state::AuthoritativeState,
    quests: impl Iterator<Item = u32>,
    exclusions: impl Fn(u32) -> BTreeSet<(usize, EntityId)>,
) -> Option<(u32, EntityId)> {
    let player = state.control.active_position(state.position.player)?;
    let mut sources = BTreeMap::new();
    for quest in quests {
        let Some(progress) = state.quests.active.get(&quest) else {
            continue;
        };
        let Some(def) = state.quests.definitions.get(&quest) else {
            continue;
        };
        if progress.complete
            || static_hints::quest_item_use_rule(quest).is_some()
            || !static_hints::quest_tool_entries(quest).is_empty()
        {
            continue;
        }
        let mut add = |kind, entry, slot| {
            sources
                .entry((kind == QuestTargetKind::Creature, entry))
                .or_insert_with(Vec::new)
                .push((quest, slot));
        };
        for target in &def.targets {
            if progress
                .objectives
                .get(target.slot)
                .copied()
                .unwrap_or_default()
                < target.required
                && static_hints::quest_spell_rule(quest, target.kind, target.entry).is_none()
            {
                add(target.kind, target.entry, target.slot);
            }
        }
        for item in &def.items {
            if state.inventory.count(item.item) < item.required {
                for (kind, entry) in static_hints::item_source_entries(item.item) {
                    add(kind, entry, usize::MAX);
                }
            }
        }
    }
    sources.retain(|_, slots| {
        slots
            .first()
            .zip(slots.last())
            .is_some_and(|(a, b)| a.0 != b.0)
    });
    if sources.is_empty() {
        return None;
    }
    let mut blocked = BTreeMap::new();
    state
        .entities
        .0
        .values()
        .filter_map(|entity| {
            let unit = match entity.kind {
                EntityKind::Unit => true,
                EntityKind::GameObject => false,
                _ => return None,
            };
            let slots = sources.get(&(unit, entity.entry))?;
            let position = entity.position?;
            let distance = position.point.distance(player.point);
            if position.map != player.map || !distance.is_finite() {
                return None;
            }
            let eligible: BTreeSet<_> = slots
                .iter()
                .filter_map(|&(quest, slot)| {
                    let excluded = blocked.entry(quest).or_insert_with(|| exclusions(quest));
                    ((slot == usize::MAX || !entity.is_dead())
                        && !objective_deferred(excluded, slot)
                        && !excluded.contains(&(slot, entity.id))
                        && !excluded.contains(&(usize::MAX, entity.id)))
                    .then_some(quest)
                })
                .collect();
            (eligible.len() > 1).then(|| {
                (
                    eligible.len(),
                    distance,
                    entity.id,
                    eligible.first().copied().unwrap(),
                )
            })
        })
        .min_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then(a.2.cmp(&b.2))
        })
        .map(|(_, _, id, quest)| (quest, id))
}

pub fn resolve(snapshot: &Snapshot, quest: u32) -> ObjectiveResolution {
    resolve_with_exclusions(snapshot, quest, &BTreeSet::new())
}

pub fn resolve_with_exclusions(
    snapshot: &Snapshot,
    quest: u32,
    excluded: &BTreeSet<(usize, EntityId)>,
) -> ObjectiveResolution {
    resolve_for_source(snapshot, quest, excluded, None)
}

pub fn resolve_for_source(
    snapshot: &Snapshot,
    quest: u32,
    excluded: &BTreeSet<(usize, EntityId)>,
    source: Option<EntityId>,
) -> ObjectiveResolution {
    resolve_for_source_with_storage(snapshot, quest, excluded, true, source, true)
}

/// Retry resolution using only observed targets and authored static hints.
/// An unavailable XY-only server marker must not hide viable spawn hints.
pub fn resolve_without_poi(
    snapshot: &Snapshot,
    quest: u32,
    excluded: &BTreeSet<(usize, EntityId)>,
) -> ObjectiveResolution {
    resolve_for_source_with_storage(snapshot, quest, excluded, false, None, true)
}

/// Keep target objectives and their search hints eligible when a caller
/// has authoritative evidence that new item collection cannot proceed.
pub fn resolve_for_source_with_storage(
    snapshot: &Snapshot,
    quest: u32,
    excluded: &BTreeSet<(usize, EntityId)>,
    allow_poi: bool,
    source: Option<EntityId>,
    allow_item_collection: bool,
) -> ObjectiveResolution {
    let Some(progress) = snapshot.state.quests.active.get(&quest) else {
        return ObjectiveResolution::NoSupportedObjective;
    };
    if progress.complete {
        return ObjectiveResolution::NoSupportedObjective;
    }
    let Some(definition) = snapshot.state.quests.definitions.get(&quest) else {
        return ObjectiveResolution::WaitingForDefinition;
    };
    let player = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player);

    let mut scripted_slot = None;
    let mut search_fallback = None;
    let mut empty_item_fallback = None;
    if let Some(rule) = static_hints::quest_item_use_rule(quest) {
        let kind: QuestTargetKind = rule.kind.into();
        if let Some(target_def) = definition
            .targets
            .iter()
            .find(|target| target.kind == kind && target.entry == rule.objective_entry)
        {
            let objective = target_def.slot;
            scripted_slot = Some(objective);
            let current = progress
                .objectives
                .get(objective)
                .copied()
                .unwrap_or_default();
            if current < target_def.required && !objective_deferred(excluded, objective) {
                if let Some(entity) = nearest_live_target(
                    snapshot,
                    player,
                    target_def.kind,
                    rule.entry,
                    |entity| {
                        !entity.is_dead() && scripted_target_eligible(snapshot, quest, entity.id)
                    },
                    objective,
                    excluded,
                ) {
                    return ObjectiveResolution::GroundedScriptedItemUse {
                        objective,
                        target: entity.id,
                        item: rule.item,
                        spell: rule.spell,
                        cast_count: rule.count,
                    };
                }
                if let Some(player) = player
                    && let Some((alternatives, source)) =
                        static_hints::scripted_item_target_spawns(quest, player.map, player.point)
                    && let Some(destination) = alternatives.first().copied()
                {
                    let destination = WorldPosition {
                        map: player.map,
                        point: destination,
                        orientation: 0.0,
                    };
                    search_fallback = Some(ObjectiveResolution::SearchArea {
                        objective,
                        destination,
                        alternatives: alternatives
                            .into_iter()
                            .map(|point| WorldPosition {
                                map: player.map,
                                point,
                                orientation: 0.0,
                            })
                            .collect(),
                        source: match source {
                            wow_infra::world_knowledge::QuestRelationSource::GeneratedWorld => {
                                "scripted-item-target-spawn"
                            }
                            wow_infra::world_knowledge::QuestRelationSource::LegacyQuestCatalog => {
                                "legacy-scripted-item-target-spawn"
                            }
                        },
                    });
                }
            }
        }
    }

    // A live target for a grounded quest-item rule takes priority over its
    // quest-bound setup object. When the target is absent, the setup object
    // can create it. The static tool entry only guides search; interaction
    // still requires a live authoritative game object.
    if snapshot.state.control.mover.is_none()
        && !excluded.contains(&(usize::MAX, EntityId(0)))
        && !scripted_slot.is_some_and(|slot| objective_deferred(excluded, slot))
    {
        let tool_entries = static_hints::quest_tool_entries(quest);
        if !tool_entries.is_empty() {
            let tool = nearest_live_gameobject_entry(snapshot, player, &tool_entries, |id| {
                !excluded.contains(&(usize::MAX, id))
            });
            if let Some(entity) = tool {
                return ObjectiveResolution::GroundedQuestTool {
                    target: entity.id,
                    activation_spell: static_hints::quest_tool_activation_spell(quest),
                };
            }
            // A matching but deferred live tool is a blocked task. Do not
            // route to a static hint for that same unresolved tool.
            if nearest_live_gameobject_entry(snapshot, player, &tool_entries, |_| true).is_none()
                && let Some(player) = player
                && let Some(destination) =
                    static_hints::nearest_quest_tool(quest, player.map, player.point)
            {
                return ObjectiveResolution::QuestToolSearch {
                    destination: WorldPosition {
                        map: player.map,
                        point: destination,
                        orientation: 0.0,
                    },
                };
            }
        }
    }

    // A search hint for the first incomplete slot is a fallback, not a
    // reason to ignore an observed target for a later slot.
    for target in &definition.targets {
        let index = target.slot;
        // A scripted item objective does not authorize an ordinary attack
        // when no live eligible target was observed.
        if scripted_slot == Some(index) || objective_deferred(excluded, index) {
            continue;
        }
        let current = progress.objectives.get(index).copied().unwrap_or_default();
        if current >= target.required {
            continue;
        }
        if let Some(entity) = nearest_live_target(
            snapshot,
            player,
            target.kind,
            target.entry,
            |entity| !entity.is_dead() && source.is_none_or(|id| id == entity.id),
            index,
            excluded,
        ) {
            if let Some(rule) = static_hints::quest_spell_rule(quest, target.kind, target.entry) {
                return rule
                    .spells
                    .iter()
                    .copied()
                    .find(|spell| snapshot.state.capabilities.spells.contains(spell))
                    .map(|spell| ObjectiveResolution::GroundedQuestSpell {
                        objective: index,
                        target: entity.id,
                        spell,
                        name: rule.name.as_str(),
                    })
                    .unwrap_or(ObjectiveResolution::QuestSpellUnavailable {
                        objective: index,
                        target: entity.id,
                        name: rule.name.as_str(),
                    });
            }
            if target.kind == QuestTargetKind::Creature
                && snapshot.state.control.mover.is_some()
                && let Some(spell) = static_hints::observed_control_spells_for_target(target.entry)
                    .iter()
                    .copied()
                    .find(|spell| snapshot.state.control.abilities.contains(spell))
            {
                return ObjectiveResolution::GroundedControlledSpell {
                    objective: index,
                    target: entity.id,
                    spell,
                };
            }
            return match target.kind {
                QuestTargetKind::Creature => ObjectiveResolution::GroundedCreature {
                    objective: index,
                    target: entity.id,
                },
                QuestTargetKind::GameObject => ObjectiveResolution::GroundedGameObject {
                    objective: index,
                    target: entity.id,
                },
            };
        }
        if search_fallback.is_some() {
            continue;
        }
        if allow_poi && let Some(destination) = poi_destination(player, definition) {
            search_fallback = Some(ObjectiveResolution::SearchArea {
                objective: index,
                destination,
                alternatives: vec![destination],
                source: "server-poi",
            });
            continue;
        }
        if let Some(player) = player {
            let alternatives =
                static_hints::target_spawns(target.kind, target.entry, player.map, player.point);
            if let Some(destination) = alternatives.first().copied() {
                let destination = WorldPosition {
                    map: player.map,
                    point: destination,
                    orientation: 0.0,
                };
                search_fallback = Some(ObjectiveResolution::SearchArea {
                    objective: index,
                    destination,
                    alternatives: alternatives
                        .into_iter()
                        .map(|point| WorldPosition {
                            map: player.map,
                            point,
                            orientation: 0.0,
                        })
                        .collect(),
                    source: "azerothcore-static-spawn",
                });
            }
        }
    }

    for item in definition.items.iter().filter(|_| allow_item_collection) {
        let current = snapshot.state.inventory.count(item.item);
        if current < item.required {
            let source_entries = static_hints::item_source_entries(item.item);
            if let Some(entity) = nearest_live_entity(snapshot, player, |entity| {
                source.is_none_or(|id| id == entity.id)
                    && !excluded.contains(&(usize::MAX, entity.id))
                    && source_entries.iter().any(|&(kind, entry)| {
                        entry == entity.entry
                            && entity.kind
                                == match kind {
                                    QuestTargetKind::Creature => EntityKind::Unit,
                                    QuestTargetKind::GameObject => EntityKind::GameObject,
                                }
                    })
            }) {
                return if entity.kind == EntityKind::Unit {
                    ObjectiveResolution::GroundedItemCreature {
                        item: item.item,
                        target: entity.id,
                        dead: entity.is_dead(),
                    }
                } else {
                    ObjectiveResolution::GroundedItemGameObject {
                        item: item.item,
                        target: entity.id,
                    }
                };
            }
            if search_fallback.is_some() {
                continue;
            }
            let destinations: Vec<_> = player
                .map(|player| {
                    static_hints::item_source_spawns(item.item, player.map, player.point)
                        .into_iter()
                        .map(|point| WorldPosition {
                            map: player.map,
                            point,
                            orientation: 0.0,
                        })
                        .collect()
                })
                .unwrap_or_default();
            let usable = !destinations.is_empty();
            let candidate = ObjectiveResolution::ItemCollection {
                item: item.item,
                required: item.required,
                current,
                destinations,
            };
            if usable {
                search_fallback = Some(candidate);
            } else if allow_poi && empty_item_fallback.is_none() {
                // An already anchored item sweep may still be useful even
                // after hints disappear. This is not a substitute for a POI.
                empty_item_fallback = Some(candidate);
            }
        }
    }
    search_fallback
        .or(empty_item_fallback)
        .unwrap_or(ObjectiveResolution::NoSupportedObjective)
}

fn nearest_live_gameobject_entry<'a>(
    snapshot: &'a Snapshot,
    player: Option<WorldPosition>,
    entries: &[u32],
    eligible: impl Fn(EntityId) -> bool,
) -> Option<&'a EntityState> {
    nearest_live_entity(snapshot, player, |entity| {
        entity.kind == EntityKind::GameObject
            && entries.contains(&entity.entry)
            && eligible(entity.id)
    })
}

fn scripted_target_eligible(snapshot: &Snapshot, quest: u32, target: EntityId) -> bool {
    const LAZY_PEONS_QUEST: u32 = 5_441;
    const PEON_SLEEPING_AURA: u32 = 17_743;
    quest != LAZY_PEONS_QUEST || snapshot.state.auras.has_any(target, &[PEON_SLEEPING_AURA])
}

fn nearest_live_target<'a>(
    snapshot: &'a Snapshot,
    player: Option<WorldPosition>,
    kind: QuestTargetKind,
    entry: u32,
    eligible: impl Fn(&EntityState) -> bool,
    objective: usize,
    excluded: &BTreeSet<(usize, EntityId)>,
) -> Option<&'a EntityState> {
    nearest_live_entity(snapshot, player, |entity| {
        entity.entry == entry
            && match kind {
                QuestTargetKind::Creature => entity.kind == EntityKind::Unit,
                QuestTargetKind::GameObject => entity.kind == EntityKind::GameObject,
            }
            && !objective_deferred(excluded, objective)
            && !excluded.contains(&(objective, entity.id))
            && !excluded.contains(&(usize::MAX, entity.id))
            && eligible(entity)
    })
}

fn nearest_live_entity(
    snapshot: &Snapshot,
    player: Option<WorldPosition>,
    matches: impl Fn(&EntityState) -> bool,
) -> Option<&EntityState> {
    let player = player?;
    let target = crate::selection::nearest_entity_id(
        snapshot
            .state
            .entities
            .0
            .values()
            .filter(|entity| matches(entity))
            .filter_map(|entity| {
                let position = entity.position?;
                (position.map == player.map)
                    .then_some((entity.id, player.point.distance(position.point)))
            }),
    )?;
    snapshot.state.entities.0.get(&target)
}

fn poi_destination(
    player: Option<WorldPosition>,
    definition: &QuestDefinition,
) -> Option<WorldPosition> {
    player?;
    let map = definition.poi_map?;
    let x = definition.poi_x?;
    let y = definition.poi_y?;
    let destination = WorldPosition {
        map,
        point: Vec3::new(x, y, 0.0),
        orientation: 0.0,
    };
    destination.point.is_finite().then_some(destination)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{EntityId, WorldPosition};
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
        quests::{QuestDefinition, QuestProgress, QuestTargetObjective},
    };

    #[test]
    fn live_target_wins_over_poi_hint() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.quests.active.insert(
            1,
            QuestProgress {
                complete: false,
                objectives: vec![0, 0, 0, 0],
            },
        );
        state.quests.definitions.insert(
            1,
            QuestDefinition {
                quest: 1,
                title: "x".into(),
                poi_map: Some(0),
                poi_x: Some(100.0),
                poi_y: Some(100.0),
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 7,
                    required: 1,
                    item_drop: 0,
                    text: String::new(),
                }],
                items: vec![],
            },
        );
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                entry: 7,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 0,
                    point: Vec3::new(10.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            resolve(&snapshot, 1),
            ObjectiveResolution::GroundedCreature {
                objective: 0,
                target: EntityId(9)
            }
        );
    }
    #[test]
    fn later_live_objective_wins_over_first_objective_search_hint() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition::default());
        state.quests.active.insert(1, QuestProgress::default());
        state.quests.definitions.insert(
            1,
            QuestDefinition {
                quest: 1,
                title: String::new(),
                poi_map: Some(0),
                poi_x: Some(100.0),
                poi_y: Some(100.0),
                targets: (0..2)
                    .map(|slot| QuestTargetObjective {
                        slot,
                        kind: QuestTargetKind::Creature,
                        entry: 7 + slot as u32,
                        required: 1,
                        item_drop: 0,
                        text: String::new(),
                    })
                    .collect(),
                items: vec![],
            },
        );
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                entry: 8,
                kind: EntityKind::Unit,
                position: Some(WorldPosition::default()),
                ..Default::default()
            },
        );
        assert_eq!(
            resolve(&Snapshot::from_state(&state), 1),
            ObjectiveResolution::GroundedCreature {
                objective: 1,
                target: EntityId(9)
            }
        );
        assert!(matches!(
            resolve_with_exclusions(
                &Snapshot::from_state(&state),
                1,
                &BTreeSet::from([(usize::MAX, EntityId(9))])
            ),
            ObjectiveResolution::SearchArea { objective: 0, .. }
        ));
        state.entities.0.insert(
            EntityId(8),
            EntityState {
                id: EntityId(8),
                entry: 7,
                kind: EntityKind::Unit,
                position: Some(WorldPosition::default()),
                ..Default::default()
            },
        );
        assert_eq!(
            resolve_with_exclusions(
                &Snapshot::from_state(&state),
                1,
                &BTreeSet::from([(0, EntityId(0))])
            ),
            ObjectiveResolution::GroundedCreature {
                objective: 1,
                target: EntityId(9)
            }
        );
        assert_eq!(
            resolve_with_exclusions(
                &Snapshot::from_state(&state),
                1,
                &BTreeSet::from([(0, EntityId(0)), (1, EntityId(0))])
            ),
            ObjectiveResolution::NoSupportedObjective
        );
        state.quests.active.get_mut(&1).unwrap().complete = true;
        assert_eq!(
            resolve(&Snapshot::from_state(&state), 1),
            ObjectiveResolution::NoSupportedObjective
        );
    }

    #[test]
    fn audit_empty_collection_hint_does_not_mask_later_source() {
        use wow_state::quests::QuestItemObjective;
        let known = 2589;
        let missing = u32::MAX;
        let player = WorldPosition::default();
        assert!(static_hints::item_source_spawns(missing, player.map, player.point).is_empty());
        assert!(!static_hints::item_source_spawns(known, player.map, player.point).is_empty());
        let mut state = AuthoritativeState::default();
        state.position.player = Some(player);
        state.quests.active.insert(3, QuestProgress::default());
        state.quests.definitions.insert(
            3,
            QuestDefinition {
                quest: 3,
                title: String::new(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![],
                items: vec![
                    QuestItemObjective {
                        item: missing,
                        required: 1,
                    },
                    QuestItemObjective {
                        item: known,
                        required: 1,
                    },
                ],
            },
        );
        let result = resolve(&Snapshot::from_state(&state), 3);
        assert!(
            matches!(&result, ObjectiveResolution::ItemCollection {item, destinations, ..}
                        if *item == known && !destinations.is_empty()),
            "{result:?}"
        );
    }

    #[test]
    fn item_source_search_prefers_nearest_live_source_not_catalog_order() {
        let item = 2589; // Linen Cloth has many indexed sources.
        let entries = static_hints::item_source_entries(item);
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition::default());
        state.quests.active.insert(3, QuestProgress::default());
        state.quests.definitions.insert(
            3,
            QuestDefinition {
                quest: 3,
                title: String::new(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![],
                items: vec![wow_state::quests::QuestItemObjective { item, required: 1 }],
            },
        );
        for (idx, &(kind, entry)) in entries.iter().take(2).enumerate() {
            let id = EntityId(10 + idx as u64);
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    entry,
                    kind: match kind {
                        QuestTargetKind::Creature => EntityKind::Unit,
                        QuestTargetKind::GameObject => EntityKind::GameObject,
                    },
                    position: Some(WorldPosition {
                        point: Vec3::new(if idx == 0 { 100.0 } else { 10.0 }, 0.0, 0.0),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        assert!(matches!(
            resolve(&Snapshot::from_state(&state), 3),
            ObjectiveResolution::GroundedItemCreature {
                target: EntityId(11),
                ..
            } | ObjectiveResolution::GroundedItemGameObject {
                target: EntityId(11),
                ..
            }
        ));
        // Only the farther source also serves a target objective.
        let (kind, entry) = entries[0];
        let mut second = state.quests.definitions[&3].clone();
        second.quest = 4;
        second.items.clear();
        second.targets.push(QuestTargetObjective {
            slot: 0,
            kind,
            entry,
            required: 1,
            item_drop: 0,
            text: String::new(),
        });
        state.quests.definitions.insert(4, second);
        state.quests.active.insert(4, Default::default());
        let choice = shared_source(&state, [3, 4].into_iter(), |_| BTreeSet::new());
        assert_eq!(choice, Some((3, EntityId(10))));
        assert!(matches!(
            resolve_for_source(
                &Snapshot::from_state(&state),
                3,
                &BTreeSet::new(),
                choice.map(|(_, id)| id)
            ),
            ObjectiveResolution::GroundedItemCreature {
                target: EntityId(10),
                ..
            } | ObjectiveResolution::GroundedItemGameObject {
                target: EntityId(10),
                ..
            }
        ));
        assert_eq!(
            shared_source(&state, [3, 4].into_iter(), |_| BTreeSet::from([(
                usize::MAX,
                EntityId(10)
            )])),
            None
        );
    }

    #[test]
    fn item_sources_honor_corpse_and_target_exclusions() {
        let mut state = AuthoritativeState::default();
        state.quests.active.insert(2, QuestProgress::default());
        state.quests.definitions.insert(
            2,
            QuestDefinition {
                quest: 2,
                title: String::new(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![],
                items: vec![wow_state::quests::QuestItemObjective {
                    item: 16305,
                    required: 1,
                }],
            },
        );
        let (kind, entry) = static_hints::item_source_entries(16305)[0];
        state.position.player = Some(WorldPosition::default());
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                entry,
                kind: match kind {
                    QuestTargetKind::Creature => EntityKind::Unit,
                    QuestTargetKind::GameObject => EntityKind::GameObject,
                },
                position: Some(WorldPosition::default()),
                ..Default::default()
            },
        );
        assert!(matches!(
            resolve(&Snapshot::from_state(&state), 2),
            ObjectiveResolution::GroundedItemCreature {
                target: EntityId(9),
                ..
            } | ObjectiveResolution::GroundedItemGameObject {
                target: EntityId(9),
                ..
            }
        ));
        assert!(matches!(
            resolve_with_exclusions(
                &Snapshot::from_state(&state),
                2,
                &BTreeSet::from([(usize::MAX, EntityId(9))])
            ),
            ObjectiveResolution::ItemCollection { item: 16305, .. }
        ));
    }

    #[test]
    fn controlled_eye_uses_observed_siphon_instead_of_attack() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 609,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.control.mover = Some(EntityId(500));
        state.control.mover_position = Some(WorldPosition {
            map: 609,
            point: Vec3::new(1.0, 0.0, 10.0),
            orientation: 0.0,
        });
        state.control.abilities.insert(51858);
        state.quests.active.insert(
            12641,
            QuestProgress {
                complete: false,
                objectives: vec![0, 0, 0, 0],
            },
        );
        state.quests.definitions.insert(
            12641,
            QuestDefinition {
                quest: 12641,
                title: "Death Comes From On High".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 28525,
                    required: 1,
                    item_drop: 0,
                    text: "Forge analyzed".into(),
                }],
                items: vec![],
            },
        );
        state.entities.0.insert(
            EntityId(900),
            EntityState {
                id: EntityId(900),
                entry: 28525,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 609,
                    point: Vec3::new(5.0, 0.0, 10.0),
                    orientation: 0.0,
                }),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            resolve(&snapshot, 12641),
            ObjectiveResolution::GroundedControlledSpell {
                objective: 0,
                target: EntityId(900),
                spell: 51858
            }
        );
    }

    #[test]
    fn survivor_requires_observed_gift_of_the_naaru_instead_of_attack() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 530,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.quests.active.insert(
            9283,
            QuestProgress {
                complete: false,
                objectives: vec![0, 0, 0, 0],
            },
        );
        state.quests.definitions.insert(
            9283,
            QuestDefinition {
                quest: 9283,
                title: "Rescue the Survivors!".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 16483,
                    required: 1,
                    item_drop: 0,
                    text: "Survivors healed".into(),
                }],
                items: vec![],
            },
        );
        state.entities.0.insert(
            EntityId(42),
            EntityState {
                id: EntityId(42),
                entry: 16483,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 530,
                    point: Vec3::new(5.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                health: Some((50, 100)),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);

        assert_eq!(
            resolve(&snapshot, 9283),
            ObjectiveResolution::QuestSpellUnavailable {
                objective: 0,
                target: EntityId(42),
                name: "Gift of the Naaru"
            }
        );
        state.capabilities.spells.insert(59542);
        assert_eq!(
            resolve(&Snapshot::from_state(&state), 9283),
            ObjectiveResolution::GroundedQuestSpell {
                objective: 0,
                target: EntityId(42),
                spell: 59542,
                name: "Gift of the Naaru"
            }
        );
    }

    fn observe_peon_sleep(state: &mut AuthoritativeState, target: EntityId) {
        state.auras.by_entity.entry(target).or_default().insert(
            0,
            wow_state::auras::AuraInstance {
                slot: 0,
                spell: 17_743,
                positive: None,
                caster: None,
                max_duration_ms: None,
                remaining_ms: None,
                observed_at_ms: None,
            },
        );
    }

    #[test]
    fn lazy_peons_excludes_already_credited_target_guid() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.quests.active.insert(
            5441,
            QuestProgress {
                complete: false,
                objectives: vec![1, 0, 0, 0],
            },
        );
        state.quests.definitions.insert(
            5441,
            QuestDefinition {
                quest: 5441,
                title: "Lazy Peons".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 10556,
                    required: 5,
                    item_drop: 0,
                    text: "Lazy Peons awakened".into(),
                }],
                items: vec![],
            },
        );
        state.entities.0.insert(
            EntityId(55),
            EntityState {
                id: EntityId(55),
                entry: 10556,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 1,
                    point: Vec3::new(2.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(56),
            EntityState {
                id: EntityId(56),
                entry: 10556,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 1,
                    point: Vec3::new(4.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        observe_peon_sleep(&mut state, EntityId(55));
        observe_peon_sleep(&mut state, EntityId(56));
        let snapshot = Snapshot::from_state(&state);
        let mut excluded = BTreeSet::new();
        excluded.insert((0, EntityId(55)));
        assert_eq!(
            resolve_with_exclusions(&snapshot, 5441, &excluded),
            ObjectiveResolution::GroundedScriptedItemUse {
                objective: 0,
                target: EntityId(56),
                item: 16114,
                spell: 19938,
                cast_count: 1
            }
        );
    }

    #[test]
    fn storage_filter_keeps_mixed_quest_kill_objectives_available() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition::default());
        state.quests.active.insert(1, QuestProgress::default());
        state.quests.definitions.insert(
            1,
            QuestDefinition {
                quest: 1,
                title: String::new(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 8,
                    required: 1,
                    item_drop: 0,
                    text: String::new(),
                }],
                items: vec![wow_state::quests::QuestItemObjective {
                    item: 16305,
                    required: 1,
                }],
            },
        );
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                entry: 8,
                kind: EntityKind::Unit,
                position: Some(WorldPosition::default()),
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            resolve_for_source_with_storage(&snapshot, 1, &BTreeSet::new(), true, None, false),
            ObjectiveResolution::GroundedCreature {
                objective: 0,
                target: EntityId(9)
            }
        );
        state
            .quests
            .definitions
            .get_mut(&1)
            .unwrap()
            .targets
            .clear();
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            resolve_for_source_with_storage(&snapshot, 1, &BTreeSet::new(), true, None, false),
            ObjectiveResolution::NoSupportedObjective
        );
    }

    #[test]
    fn item_objective_uses_authoritative_inventory_count() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.quests.active.insert(
            2,
            QuestProgress {
                complete: false,
                objectives: vec![0, 0, 0, 0],
            },
        );
        state.quests.definitions.insert(
            2,
            QuestDefinition {
                quest: 2,
                title: "item quest".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![],
                items: vec![wow_state::quests::QuestItemObjective {
                    item: 16305,
                    required: 1,
                }],
            },
        );
        state.inventory.items.insert(16305, 1);
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            resolve(&snapshot, 2),
            ObjectiveResolution::NoSupportedObjective
        );
    }

    #[test]
    fn lazy_peons_selects_only_live_observed_sleeping_target_never_attacks() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 1,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.quests.active.insert(
            5441,
            QuestProgress {
                complete: false,
                objectives: vec![0, 0, 0, 0],
            },
        );
        state.quests.definitions.insert(
            5441,
            QuestDefinition {
                quest: 5441,
                title: "Lazy Peons".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 10556,
                    required: 5,
                    item_drop: 0,
                    text: "Lazy Peons awakened".into(),
                }],
                items: vec![],
            },
        );
        state.entities.0.insert(
            EntityId(55),
            EntityState {
                id: EntityId(55),
                entry: 10556,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 1,
                    point: Vec3::new(3.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        let mut asleep = state.entities.0[&EntityId(55)].clone();
        asleep.id = EntityId(56);
        asleep.position.as_mut().unwrap().point.x = 6.0;
        state.entities.0.insert(asleep.id, asleep);
        observe_peon_sleep(&mut state, EntityId(56));
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            resolve(&snapshot, 5441),
            ObjectiveResolution::GroundedScriptedItemUse {
                objective: 0,
                target: EntityId(56),
                item: 16114,
                spell: 19938,
                cast_count: 1
            }
        );
        state.auras.by_entity.clear();
        assert!(!matches!(
            resolve(&Snapshot::from_state(&state), 5441),
            ObjectiveResolution::GroundedScriptedItemUse { .. }
                | ObjectiveResolution::GroundedCreature { .. }
        ));
    }

    #[test]
    fn inoculation_uses_grounded_item_rule_for_authoritative_live_target() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 530,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.quests.active.insert(
            9303,
            QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        state.quests.definitions.insert(
            9303,
            QuestDefinition {
                quest: 9303,
                title: "Inoculation".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 16534,
                    required: 6,
                    item_drop: 0,
                    text: "Nestlewood Owlkin inoculated".into(),
                }],
                items: vec![],
            },
        );
        state.entities.0.insert(
            EntityId(93),
            EntityState {
                id: EntityId(93),
                entry: 16518,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 530,
                    point: Vec3::new(4.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                health: Some((100, 100)),
                ..Default::default()
            },
        );

        assert_eq!(
            resolve(&Snapshot::from_state(&state), 9303),
            ObjectiveResolution::GroundedScriptedItemUse {
                objective: 0,
                target: EntityId(93),
                item: 22962,
                spell: 29528,
                cast_count: 1,
            }
        );
    }

    #[test]
    fn quest_item_use_requires_matching_authoritative_template_spell() {
        use wow_state::inventory::ItemTemplateMetadata;

        let mut state = AuthoritativeState::default();
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            item_use_metadata_status(&snapshot, 22962, 29528),
            ItemUseMetadataStatus::Missing
        );

        state.inventory.item_metadata.insert(
            22962,
            ItemTemplateMetadata {
                use_spell_id: 29529,
                ..Default::default()
            },
        );
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            item_use_metadata_status(&snapshot, 22962, 29528),
            ItemUseMetadataStatus::Mismatch {
                observed_spell: 29529
            }
        );

        state
            .inventory
            .item_metadata
            .get_mut(&22962)
            .unwrap()
            .use_spell_id = 29528;
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            item_use_metadata_status(&snapshot, 22962, 29528),
            ItemUseMetadataStatus::Matches
        );
    }

    #[test]
    fn quest_search_candidates_use_the_controlled_mover_map_and_position() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(100.0, 200.0, 0.0),
            orientation: 0.0,
        });
        state.control.mover = Some(EntityId(9));
        state.control.mover_position = Some(WorldPosition {
            map: 1,
            point: Vec3::new(50.0, 60.0, 2.0),
            orientation: 0.0,
        });
        state.quests.active.insert(
            5441,
            QuestProgress {
                complete: false,
                objectives: vec![0],
            },
        );
        state.quests.definitions.insert(
            5441,
            QuestDefinition {
                quest: 5441,
                title: "Lazy Peons".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 10556,
                    required: 5,
                    item_drop: 0,
                    text: "Lazy Peons awakened".into(),
                }],
                items: vec![],
            },
        );

        let resolution = resolve(&Snapshot::from_state(&state), 5441);
        let ObjectiveResolution::SearchArea { destination, .. } = resolution else {
            panic!("expected a static quest search destination");
        };
        assert_eq!(destination.map, 1);
    }

    #[test]
    fn scripted_temporary_creature_item_target_resolves_only_from_live_state() {
        let mut state = AuthoritativeState::default();
        state.position.player = Some(WorldPosition {
            map: 530,
            point: Vec3::new(0.0, 0.0, 0.0),
            orientation: 0.0,
        });
        state.quests.active.insert(
            10584,
            QuestProgress {
                complete: false,
                objectives: vec![0, 0, 0, 0],
            },
        );
        state.quests.definitions.insert(
            10584,
            QuestDefinition {
                quest: 10584,
                title: "Picking Up Some Power Converters".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![QuestTargetObjective {
                    slot: 0,
                    kind: QuestTargetKind::Creature,
                    entry: 21731,
                    required: 5,
                    item_drop: 0,
                    text: "Electromentals collected".into(),
                }],
                items: vec![],
            },
        );

        let absent_target = Snapshot::from_state(&state);
        assert!(matches!(
            resolve(&absent_target, 10584),
            ObjectiveResolution::QuestToolSearch { .. }
        ));
        state
            .quests
            .definitions
            .get_mut(&10584)
            .unwrap()
            .targets
            .push(QuestTargetObjective {
                slot: 1,
                kind: QuestTargetKind::Creature,
                entry: 77777,
                required: 1,
                item_drop: 0,
                text: "alternate work".into(),
            });
        let tool_entry = static_hints::quest_tool_entries(10584)[0];
        for (id, entry, kind, distance) in [
            (EntityId(100), tool_entry, EntityKind::GameObject, 1.0),
            (EntityId(101), tool_entry, EntityKind::GameObject, 2.0),
            (EntityId(102), 77777, EntityKind::Unit, 4.0),
        ] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    entry,
                    kind,
                    position: Some(WorldPosition {
                        map: 530,
                        point: Vec3::new(distance, 0.0, 0.0),
                        orientation: 0.0,
                    }),
                    ..Default::default()
                },
            );
        }
        let snapshot = Snapshot::from_state(&state);
        assert!(matches!(
            resolve_with_exclusions(
                &snapshot,
                10584,
                &BTreeSet::from([(usize::MAX, EntityId(100))])
            ),
            ObjectiveResolution::GroundedQuestTool {
                target: EntityId(101),
                ..
            }
        ));
        for excluded in [
            BTreeSet::from([(usize::MAX, EntityId(100)), (usize::MAX, EntityId(101))]),
            BTreeSet::from([(usize::MAX, EntityId(0))]),
            BTreeSet::from([(0, EntityId(0))]),
        ] {
            assert_eq!(
                resolve_with_exclusions(&snapshot, 10584, &excluded),
                ObjectiveResolution::GroundedCreature {
                    objective: 1,
                    target: EntityId(102)
                }
            );
        }

        state.entities.0.insert(
            EntityId(10584),
            EntityState {
                id: EntityId(10584),
                entry: 21729,
                kind: EntityKind::Unit,
                position: Some(WorldPosition {
                    map: 530,
                    point: Vec3::new(3.0, 0.0, 0.0),
                    orientation: 0.0,
                }),
                health: Some((100, 100)),
                ..Default::default()
            },
        );
        let live_target = Snapshot::from_state(&state);
        assert_eq!(
            resolve(&live_target, 10584),
            ObjectiveResolution::GroundedScriptedItemUse {
                objective: 0,
                target: EntityId(10584),
                item: 30656,
                spell: 37136,
                cast_count: 1,
            }
        );
        // Pending scripted credit must not select another target or tool for
        // this objective, even when both remain visible.
        assert_eq!(
            resolve_with_exclusions(&live_target, 10584, &BTreeSet::from([(0, EntityId(0))])),
            ObjectiveResolution::GroundedCreature {
                objective: 1,
                target: EntityId(102)
            }
        );
    }
}
