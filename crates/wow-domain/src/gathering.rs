//! Stock WotLK open-lock profession spells. Do not use tracking or training spells.
pub const HERBALISM_SKILL: u32 = 182;
pub const MINING_SKILL: u32 = 186;
pub const MINING_PICK: u32 = 2901;
pub const SKINNING_SKILL: u32 = 393;
pub const SKINNING_KNIFE: u32 = 7005;
pub const SKINNING_SPELLS: &[u32] = &[50305, 32678, 10768, 8618, 8617, 8613];
pub const HERBALISM_SPELLS: &[u32] = &[50300, 28695, 11993, 3570, 2368, 2366];
pub const MINING_SPELLS: &[u32] = &[50310, 29354, 10248, 3564, 2576, 2575];

pub fn is_resource_spell(spell: u32) -> bool {
    HERBALISM_SPELLS.contains(&spell) || MINING_SPELLS.contains(&spell)
}
