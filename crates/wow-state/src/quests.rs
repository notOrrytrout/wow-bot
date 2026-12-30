use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wow_domain::EntityId;

/// Return whether an AzerothCore 3.3.5a quest-giver status has an available quest icon.
pub const fn quest_giver_has_available_quest(status: u8) -> bool {
    matches!(status, 2 | 4 | 7 | 8)
}

/// Return whether an AzerothCore 3.3.5a quest-giver status has a reward icon.
pub const fn quest_giver_has_reward(status: u8) -> bool {
    matches!(status, 3 | 6 | 9 | 10)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuestProgress {
    pub complete: bool,
    pub objectives: Vec<u32>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuestOffer {
    pub giver: EntityId,
    pub icon: u32,
}

/// Inventory information from the complete server reward offer, independent
/// of the ordered user choice. Spell effects can carry additional rewards.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FixedQuestRewards {
    pub items: Vec<(u32, u32)>,
    pub has_reward_spell: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum QuestTurnInStage {
    RequestItems {
        can_complete: bool,
    },
    OfferReward {
        reward_items: Vec<u32>,
        /// Server-offered choice quantities, in the exact choice order.
        /// Historical observations without quantities cannot compare proceeds.
        #[serde(default)]
        reward_counts: Vec<u32>,
        /// Incomplete or historical offers cannot prove the absence of fixed items.
        #[serde(default)]
        fixed_rewards: Option<FixedQuestRewards>,
        // True only for the complete validated server offer with no item
        // choices, guaranteed items, or reward spell. Historical/incomplete
        // observations default to unknown, not proof of an itemless reward.
        #[serde(default)]
        itemless: bool,
    },
}

impl QuestTurnInStage {
    /// A zero-choice offer uses the protocol's sole reward index zero.
    /// Nonempty offers require the original ordered positive item quantities.
    pub fn valid_reward_index(&self, index: u32) -> bool {
        let Self::OfferReward {
            reward_items,
            reward_counts,
            ..
        } = self
        else {
            return false;
        };
        reward_items.len() == reward_counts.len()
            && reward_items.len() <= 6
            && reward_items.iter().all(|&item| item != 0)
            && reward_counts.iter().all(|&count| count != 0)
            && if reward_items.is_empty() {
                index == 0
            } else {
                (index as usize) < reward_items.len()
            }
    }

    pub fn proven_itemless(&self) -> bool {
        matches!(self, Self::OfferReward { reward_items, reward_counts, fixed_rewards, itemless: true }
            if reward_items.is_empty() && reward_counts.is_empty()
                && fixed_rewards.as_ref().is_none_or(|fixed| fixed.items.is_empty() && !fixed.has_reward_spell))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestTurnInDialog {
    pub giver: EntityId,
    pub stage: QuestTurnInStage,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum QuestTargetKind {
    Creature,
    GameObject,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestTargetObjective {
    pub slot: usize,
    pub kind: QuestTargetKind,
    pub entry: u32,
    pub required: u32,
    pub item_drop: u32,
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestItemObjective {
    pub item: u32,
    pub required: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QuestDefinition {
    pub quest: u32,
    pub title: String,
    pub poi_map: Option<u32>,
    pub poi_x: Option<f32>,
    pub poi_y: Option<f32>,
    pub targets: Vec<QuestTargetObjective>,
    pub items: Vec<QuestItemObjective>,
}

pub const QUEST_JOURNAL_CAPACITY: usize = 25;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QuestState {
    #[serde(default)]
    pub journal_authoritative: bool,
    #[serde(default)]
    pub log_full_reported: bool,
    pub active: BTreeMap<u32, QuestProgress>,
    pub completed: Vec<u32>,
    pub giver_status: BTreeMap<EntityId, u8>,
    pub offers: BTreeMap<u32, QuestOffer>,
    pub definitions: BTreeMap<u32, QuestDefinition>,
    pub turn_in: BTreeMap<u32, QuestTurnInDialog>,
}

impl QuestState {
    pub fn is_log_full(&self) -> bool {
        self.log_full_reported || self.active.len() >= QUEST_JOURNAL_CAPACITY
    }

    pub fn has_authoritative_log_space(&self) -> bool {
        self.journal_authoritative && !self.is_log_full()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn itemless_offer_requires_explicit_validated_evidence() {
        for (reward_items, itemless, expected) in [
            (vec![], false, false),
            (vec![], true, true),
            (vec![123], true, false),
            (vec![123], false, false),
        ] {
            assert_eq!(
                QuestTurnInStage::OfferReward {
                    reward_counts: vec![1; reward_items.len()],
                    reward_items,
                    fixed_rewards: None,
                    itemless
                }
                .proven_itemless(),
                expected
            );
        }
        assert!(!QuestTurnInStage::RequestItems { can_complete: true }.proven_itemless());
        let historical: QuestTurnInStage =
            serde_json::from_value(serde_json::json!({"OfferReward": {"reward_items": []}}))
                .unwrap();
        assert!(!historical.proven_itemless());
    }

    #[test]
    fn reward_index_requires_exact_server_choice_quantities() {
        let offer = QuestTurnInStage::OfferReward {
            reward_items: vec![11475, 2690],
            reward_counts: vec![1, 1],
            fixed_rewards: None,
            itemless: false,
        };
        assert!(offer.valid_reward_index(0));
        assert!(offer.valid_reward_index(1));
        assert!(!offer.valid_reward_index(2));
        let historical: QuestTurnInStage = serde_json::from_value(
            serde_json::json!({"OfferReward":{"reward_items":[11475,2690]}}),
        )
        .unwrap();
        assert!(!historical.valid_reward_index(0));
        assert!(!QuestTurnInStage::RequestItems { can_complete: true }.valid_reward_index(0));
        let itemless = QuestTurnInStage::OfferReward {
            reward_items: vec![],
            reward_counts: vec![],
            fixed_rewards: None,
            itemless: true,
        };
        assert!(itemless.valid_reward_index(0));
        assert!(!itemless.valid_reward_index(1));
    }

    #[test]
    fn quest_giver_dialog_statuses_match_azerothcore_335a() {
        for status in [2, 4, 7, 8] {
            assert!(quest_giver_has_available_quest(status));
        }
        for status in [3, 6, 9, 10] {
            assert!(quest_giver_has_reward(status));
        }
        for status in [0, 1, 5, 11, u8::MAX] {
            assert!(!quest_giver_has_available_quest(status));
            assert!(!quest_giver_has_reward(status));
        }
    }
}
