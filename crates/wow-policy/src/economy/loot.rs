use wow_domain::EntityId;
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState},
};

/// A lootable object is not a creature. For creatures and unclassified
/// entities a confirmed death is required; absence isn't death evidence.
pub fn can_attempt_observed_loot(entity: &EntityState) -> bool {
    entity.kind == EntityKind::GameObject || entity.is_dead()
}

/// Default range (yards) to opportunistically open a nearby unlocked chest/crate.
pub const OPPORTUNISTIC_CHEST_RANGE_YARDS: f32 = 25.0;

/// A generic chest probe may only claim a catalog-known quest-only item source
/// when the authoritative active journal still needs one of its items. The normal
/// quest resolver remains responsible for explicit objective/source interactions.
fn opportunistic_quest_object_allowed(snapshot: &Snapshot, entry: u32) -> bool {
    use std::{collections::BTreeSet, sync::OnceLock};
    use wow_state::quests::QuestTargetKind;
    let catalog = wow_infra::world_knowledge::embedded_azerothcore_catalog();
    static KNOWN_QUEST_ONLY: OnceLock<BTreeSet<u32>> = OnceLock::new();
    let known = KNOWN_QUEST_ONLY.get_or_init(|| catalog.quest_only_gameobject_entries());
    if !known.contains(&entry) {
        return true;
    }
    let journal = &snapshot.state.quests;
    let inventory = &snapshot.state.inventory;
    if !journal.journal_authoritative {
        return false;
    }
    let needs = |item, required| {
        inventory
            .carried_count(item)
            .is_some_and(|count| count < required)
            && catalog
                .item_source_entries(item)
                .contains(&(QuestTargetKind::GameObject, entry))
    };
    journal.active.iter().any(|(&quest, progress)| {
        !progress.complete
            && if let Some(definition) = journal.definitions.get(&quest) {
                definition
                    .items
                    .iter()
                    .any(|item| needs(item.item, item.required))
            } else {
                // Keep existing catalog fallback for active quests awaiting definitions.
                catalog.quest(quest).is_some_and(|definition| {
                    definition
                        .items
                        .iter()
                        .any(|item| needs(item.item, item.required))
                })
            }
    })
}

/// Revalidate the same live object eligibility at selection and after approach.
pub fn opportunistic_chest_target_eligible(snapshot: &Snapshot, entity: &EntityState) -> bool {
    entity.kind == EntityKind::GameObject
        && entity.resource_node_ready
        && entity.interactable
        && opportunistic_quest_object_allowed(snapshot, entity.entry)
}

/// Select the nearest observed, ready chest/crate when safe and out of combat.
pub fn nearest_opportunistic_chest(
    snapshot: &Snapshot,
    player: EntityId,
    max_distance: f32,
    ignore: &dyn Fn(EntityId) -> bool,
) -> Option<EntityId> {
    if !crate::safety::player_can_do_stationary_work(snapshot)
        || snapshot.state.inventory.free_slots == 0
        || snapshot
            .state
            .entities
            .0
            .get(&player)
            .and_then(EntityState::in_combat)
            != Some(false)
    {
        return None;
    }
    let origin = snapshot
        .state
        .control
        .active_position(snapshot.state.position.player)?;
    snapshot
        .state
        .entities
        .0
        .values()
        .filter(|entity| {
            opportunistic_chest_target_eligible(snapshot, entity) && !ignore(entity.id)
        })
        .filter_map(|entity| {
            let pos = entity.position?;
            if pos.map != origin.map || !pos.point.is_finite() {
                return None;
            }
            let dist = origin.point.distance(pos.point);
            (dist.is_finite() && dist <= max_distance).then_some((dist, entity.id))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, id)| id)
}

/// A server-observed group loot method. Unknown values must stay `Unknown` so
/// policy cannot treat master loot or an unsupported method as a roll method.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GroupLootMethod {
    Unknown,
    FreeForAll,
    RoundRobin,
    MasterLoot,
    GroupLoot,
    NeedBeforeGreed,
}

/// The choices currently allowed by one authoritative roll request.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct LootRollChoices {
    pub pass: bool,
    pub need: bool,
    pub greed: bool,
    pub disenchant: bool,
}

/// A live request parsed from the server's roll-start message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LootRollRequest {
    pub item: EntityId,
    pub item_id: u32,
    pub expires_at_ms: u64,
    pub choices: LootRollChoices,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LootEligibility {
    Unknown,
    Ineligible,
    Eligible,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LootRollVote {
    Pass,
    Need,
    Greed,
    Disenchant,
}

/// Per-operator limits for automatic group loot rolls.
///
/// Defaults pass every roll. A non-pass choice requires an explicit setting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GroupLootPolicy {
    pub need_usable_upgrades: bool,
    pub greed_non_upgrades: bool,
    pub disenchant_non_upgrades: bool,
    pub max_need_quality: u32,
}

impl Default for GroupLootPolicy {
    fn default() -> Self {
        Self {
            need_usable_upgrades: false,
            greed_non_upgrades: false,
            disenchant_non_upgrades: false,
            max_need_quality: 4,
        }
    }
}

/// Select a vote only from a live eligible request and a roll-based loot
/// method. Unknown eligibility or incomplete upgrade evidence never permits
/// need, greed, or disenchant. When enabled, configured choices are considered
/// in upgrade-first order, then the server-allowed pass choice.
pub fn group_loot_vote(
    method: GroupLootMethod,
    request: Option<&LootRollRequest>,
    now_ms: u64,
    eligibility: LootEligibility,
    usable_upgrade: Option<bool>,
    quality: Option<u32>,
    policy: GroupLootPolicy,
) -> Option<LootRollVote> {
    let request = request?;
    if now_ms >= request.expires_at_ms
        || eligibility != LootEligibility::Eligible
        || !matches!(
            method,
            GroupLootMethod::GroupLoot | GroupLootMethod::NeedBeforeGreed
        )
    {
        return None;
    }

    let choices = request.choices;
    if policy.need_usable_upgrades
        && usable_upgrade == Some(true)
        && quality.is_some_and(|quality| quality <= policy.max_need_quality)
        && choices.need
    {
        return Some(LootRollVote::Need);
    }
    if policy.disenchant_non_upgrades && usable_upgrade == Some(false) && choices.disenchant {
        return Some(LootRollVote::Disenchant);
    }
    if policy.greed_non_upgrades && usable_upgrade == Some(false) && choices.greed {
        return Some(LootRollVote::Greed);
    }
    choices.pass.then_some(LootRollVote::Pass)
}

#[derive(Clone, Copy, Debug)]
pub struct LootIntent {
    pub target: EntityId,
    pub generation: u64,
}
pub fn still_current(state: &Snapshot, intent: LootIntent) -> bool {
    state.state.inventory.current_loot == Some(intent.target)
        && state.state.inventory.loot_generation == intent.generation
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_confirmed_dead_creatures_and_objects_pass_loot_evidence() {
        let mut entity = EntityState {
            kind: EntityKind::Unit,
            ..Default::default()
        };
        assert!(!can_attempt_observed_loot(&entity));
        entity.health = Some((10, 10));
        assert!(!can_attempt_observed_loot(&entity));
        entity.health = Some((0, 10));
        assert!(can_attempt_observed_loot(&entity));
        entity.kind = EntityKind::GameObject;
        entity.health = None;
        assert!(can_attempt_observed_loot(&entity));
    }

    fn request() -> LootRollRequest {
        LootRollRequest {
            item: EntityId(7),
            item_id: 123,
            expires_at_ms: 100,
            choices: LootRollChoices {
                pass: true,
                need: true,
                greed: true,
                disenchant: true,
            },
        }
    }

    #[test]
    fn group_loot_defaults_to_passing_a_live_eligible_roll() {
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::NeedBeforeGreed,
                Some(&request()),
                0,
                LootEligibility::Eligible,
                Some(true),
                Some(3),
                GroupLootPolicy::default(),
            ),
            Some(LootRollVote::Pass)
        );
    }

    #[test]
    fn need_requires_a_configured_usable_upgrade_and_allowed_choice() {
        let policy = GroupLootPolicy {
            need_usable_upgrades: true,
            ..GroupLootPolicy::default()
        };
        let request = request();
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::NeedBeforeGreed,
                Some(&request),
                0,
                LootEligibility::Eligible,
                Some(true),
                Some(3),
                policy,
            ),
            Some(LootRollVote::Need)
        );
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::NeedBeforeGreed,
                Some(&request),
                0,
                LootEligibility::Eligible,
                Some(true),
                None,
                policy,
            ),
            Some(LootRollVote::Pass)
        );
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::NeedBeforeGreed,
                Some(&request),
                0,
                LootEligibility::Eligible,
                Some(true),
                Some(3),
                GroupLootPolicy {
                    max_need_quality: 2,
                    ..policy
                },
            ),
            Some(LootRollVote::Pass)
        );
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::NeedBeforeGreed,
                Some(&LootRollRequest {
                    choices: LootRollChoices {
                        need: false,
                        ..request.choices
                    },
                    ..request
                }),
                0,
                LootEligibility::Eligible,
                Some(true),
                Some(3),
                policy,
            ),
            Some(LootRollVote::Pass)
        );
    }

    #[test]
    fn unknown_or_ineligible_rolls_and_non_roll_methods_are_not_voted() {
        let request = request();
        for (method, eligibility, request) in [
            (
                GroupLootMethod::NeedBeforeGreed,
                LootEligibility::Unknown,
                Some(&request),
            ),
            (
                GroupLootMethod::GroupLoot,
                LootEligibility::Ineligible,
                Some(&request),
            ),
            (
                GroupLootMethod::MasterLoot,
                LootEligibility::Eligible,
                Some(&request),
            ),
            (
                GroupLootMethod::Unknown,
                LootEligibility::Eligible,
                Some(&request),
            ),
            (GroupLootMethod::GroupLoot, LootEligibility::Eligible, None),
        ] {
            assert_eq!(
                group_loot_vote(
                    method,
                    request,
                    0,
                    eligibility,
                    Some(false),
                    Some(3),
                    GroupLootPolicy {
                        greed_non_upgrades: true,
                        ..GroupLootPolicy::default()
                    },
                ),
                None
            );
        }
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::NeedBeforeGreed,
                Some(&request),
                request.expires_at_ms,
                LootEligibility::Eligible,
                Some(true),
                Some(3),
                GroupLootPolicy {
                    need_usable_upgrades: true,
                    ..GroupLootPolicy::default()
                },
            ),
            None
        );
    }

    #[test]
    fn non_upgrade_rolls_require_known_non_upgrade_evidence() {
        let request = request();
        let policy = GroupLootPolicy {
            greed_non_upgrades: true,
            disenchant_non_upgrades: true,
            ..GroupLootPolicy::default()
        };
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::GroupLoot,
                Some(&request),
                0,
                LootEligibility::Eligible,
                None,
                None,
                policy,
            ),
            Some(LootRollVote::Pass)
        );
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::GroupLoot,
                Some(&request),
                0,
                LootEligibility::Eligible,
                Some(false),
                Some(2),
                policy,
            ),
            Some(LootRollVote::Disenchant)
        );
        assert_eq!(
            group_loot_vote(
                GroupLootMethod::GroupLoot,
                Some(&LootRollRequest {
                    choices: LootRollChoices {
                        disenchant: false,
                        ..request.choices
                    },
                    ..request
                }),
                0,
                LootEligibility::Eligible,
                Some(false),
                Some(2),
                policy,
            ),
            Some(LootRollVote::Greed)
        );
    }

    #[test]
    fn opportunistic_loot_requires_active_unmet_need_for_persistent_quest_item() {
        use wow_state::quests::{QuestDefinition, QuestItemObjective, QuestProgress};
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.inventory.free_slots = 4;
        state.inventory.totals_authoritative = true;
        state.position.player = Some(wow_domain::WorldPosition::default());
        let player = EntityId(1);
        state.session.character_guid = Some(player.0);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        let milly = EntityId(2);
        let ordinary = EntityId(3);
        for (id, entry, x) in [(milly, 161557, 2.), (ordinary, 0, 5.)] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::GameObject,
                    entry,
                    resource_node_ready: true,
                    interactable: true,
                    position: Some(wow_domain::WorldPosition {
                        point: wow_domain::Vec3::new(x, 0., 0.),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            );
        }
        let select = |state: &wow_state::AuthoritativeState| {
            nearest_opportunistic_chest(
                &Snapshot::from_state(state),
                player,
                OPPORTUNISTIC_CHEST_RANGE_YARDS,
                &|_| false,
            )
        };
        state.quests.journal_authoritative = true;
        state.quests.active.insert(33, QuestProgress::default());
        assert_eq!(
            select(&state),
            Some(ordinary),
            "unrelated active journal cannot authorize quest-only loot"
        );
        state.quests.active.insert(3904, QuestProgress::default());
        assert_eq!(
            select(&state),
            Some(milly),
            "known active need can use the existing catalog fallback"
        );
        state.quests.definitions.insert(
            3904,
            QuestDefinition {
                quest: 3904,
                title: "Milly's Harvest".into(),
                poi_map: None,
                poi_x: None,
                poi_y: None,
                targets: vec![],
                items: vec![QuestItemObjective {
                    item: 11119,
                    required: 8,
                }],
            },
        );
        state.inventory.items.insert(11119, 7);
        assert_eq!(select(&state), Some(milly));
        state.inventory.items.insert(11119, 8);
        assert_eq!(select(&state), Some(ordinary));
        state.inventory.items.insert(11119, 0);
        state.quests.active.get_mut(&3904).unwrap().complete = true;
        assert_eq!(select(&state), Some(ordinary));
        state.quests.active.get_mut(&3904).unwrap().complete = false;
        state.quests.journal_authoritative = false;
        assert_eq!(select(&state), Some(ordinary));
        state.quests.journal_authoritative = true;
        state.inventory.totals_authoritative = false;
        assert_eq!(select(&state), Some(ordinary));
        state.inventory.totals_authoritative = true;
        state
            .quests
            .definitions
            .get_mut(&3904)
            .unwrap()
            .items
            .clear();
        assert_eq!(
            select(&state),
            Some(ordinary),
            "server definition takes precedence over static hints"
        );
        assert!(
            !state.quests.active[&3904].complete,
            "selection does not confirm quest credit"
        );
    }

    #[test]
    fn nearest_opportunistic_chest_respects_combat_bags_distance_and_ignore() {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.inventory.free_slots = 4;
        state.position.player = Some(wow_domain::WorldPosition::default());
        let player = EntityId(1);
        state.session.character_guid = Some(player.0);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                ..Default::default()
            },
        );
        let chest = |id, x| EntityState {
            id: EntityId(id),
            kind: EntityKind::GameObject,
            position: Some(wow_domain::WorldPosition {
                point: wow_domain::Vec3::new(x, 0.0, 0.0),
                ..Default::default()
            }),
            interactable: true,
            resource_node_ready: true,
            ..Default::default()
        };
        state.entities.0.insert(EntityId(10), chest(10, 20.0));
        state.entities.0.insert(EntityId(11), chest(11, 8.0));
        state.entities.0.insert(EntityId(12), chest(12, 40.0));

        let snap = Snapshot::from_state(&state);
        assert_eq!(
            nearest_opportunistic_chest(&snap, player, OPPORTUNISTIC_CHEST_RANGE_YARDS, &|_| false),
            Some(EntityId(11))
        );
        assert_eq!(
            nearest_opportunistic_chest(&snap, player, OPPORTUNISTIC_CHEST_RANGE_YARDS, &|id| id
                == EntityId(11)),
            Some(EntityId(10))
        );

        state.entities.0.get_mut(&player).unwrap().unit_flags = Some(0x0008_0000);
        let combat = Snapshot::from_state(&state);
        assert_eq!(
            nearest_opportunistic_chest(&combat, player, OPPORTUNISTIC_CHEST_RANGE_YARDS, &|_| {
                false
            }),
            None
        );

        state.entities.0.get_mut(&player).unwrap().unit_flags = Some(0);
        state.inventory.free_slots = 0;
        let full = Snapshot::from_state(&state);
        assert_eq!(
            nearest_opportunistic_chest(&full, player, OPPORTUNISTIC_CHEST_RANGE_YARDS, &|_| false),
            None
        );
    }
}
