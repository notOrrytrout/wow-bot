//! Stock WotLK open-lock profession spells. Do not use tracking or training spells.
pub const HERBALISM_SKILL: u32 = 182;
pub const MINING_SKILL: u32 = 186;
pub const MINING_PICK: u32 = 2901;
pub const MINING_TOOL_CATEGORY: u32 = 165;
pub const SKINNING_SKILL: u32 = 393;
pub const SKINNING_KNIFE: u32 = 7005;
pub const SKINNING_TOOL_CATEGORY: u32 = 166;
pub const SKINNING_SPELLS: &[u32] = &[50305, 32678, 10768, 8618, 8617, 8613];
pub const HERBALISM_SPELLS: &[u32] = &[50300, 28695, 11993, 3570, 2368, 2366];
pub const MINING_SPELLS: &[u32] = &[50310, 29354, 10248, 3564, 2576, 2575];

pub fn is_resource_spell(spell: u32) -> bool {
    HERBALISM_SPELLS.contains(&spell) || MINING_SPELLS.contains(&spell)
}

use crate::EntityId;
use serde::{Deserialize, Serialize};

/// Stock one-use profession casts. Callers cannot substitute arbitrary spells.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfessionProcess {
    Disenchant,
    Milling,
    Prospecting,
}

impl ProfessionProcess {
    pub const fn spell(self) -> u32 {
        match self {
            Self::Disenchant => 13262,
            Self::Milling => 51005,
            Self::Prospecting => 31252,
        }
    }

    pub const fn skill(self) -> u32 {
        match self {
            Self::Disenchant => 333,
            Self::Milling => 773,
            Self::Prospecting => 755,
        }
    }

    pub const fn input_count(self) -> u32 {
        match self {
            Self::Disenchant => 1,
            Self::Milling | Self::Prospecting => 5,
        }
    }

    /// The stock game reports these distinct loot window types.
    pub const fn loot_type(self) -> u8 {
        match self {
            Self::Disenchant => 4,
            Self::Milling => 8,
            Self::Prospecting => 7,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProfessionItemSelection {
    pub item: u32,
    pub item_guid: EntityId,
    pub backpack_slot: u8,
    pub stack_count: u32,
}

impl ProfessionItemSelection {
    pub fn valid_for(self, operation: ProfessionProcess) -> bool {
        self.item != 0
            && self.item_guid.0 != 0
            && (23..39).contains(&self.backpack_slot)
            && self.stack_count >= operation.input_count()
            && (!matches!(operation, ProfessionProcess::Disenchant) || self.stack_count == 1)
    }
}

pub fn is_processing_spell(spell: u32) -> bool {
    [
        ProfessionProcess::Disenchant,
        ProfessionProcess::Milling,
        ProfessionProcess::Prospecting,
    ]
    .into_iter()
    .any(|operation| operation.spell() == spell)
}
