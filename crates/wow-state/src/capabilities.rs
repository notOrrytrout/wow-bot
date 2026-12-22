use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use wow_domain::EntityId;

pub const OVERPOWER_SPELL: u32 = 7384;
pub const TASTE_FOR_BLOOD_PROC: u32 = 60503;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TalentRank {
    pub talent_id: u32,
    /// WotLK sends talent rank as zero based; convert to points when ranking trees.
    pub rank: u8,
}

/// A read-only talent tab snapshot, indexed by its position in the group list.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TalentGroupSnapshot {
    pub talents: Vec<TalentRank>,
    pub glyph_properties: Vec<u16>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TalentObservationProvenance {
    pub character: EntityId,
    pub world_entry_revision: wow_domain::StateRevision,
    pub observation_revision: wow_domain::StateRevision,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RuneState {
    pub rune_type: u8,
    pub ready: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CapabilityState {
    pub class_id: Option<u8>,
    pub talent_group_count: Option<u8>,
    pub active_talent_group: Option<u8>,
    #[serde(default)]
    pub unspent_talent_points: Option<u32>,
    #[serde(default)]
    pub talent_observation: Option<TalentObservationProvenance>,
    #[serde(default)]
    pub talent_groups: Option<Vec<TalentGroupSnapshot>>,
    pub active_talents: Vec<TalentRank>,
    /// Active GlyphProperties.dbc IDs for the current talent group. `None` means unknown.
    #[serde(default)]
    pub active_glyph_properties: Option<Vec<u16>>,
    pub specialization_tree: Option<u8>,
    pub spells: BTreeSet<u32>,
    pub spell_cooldowns: BTreeMap<u32, u64>,
    pub global_cooldown_spell: Option<u32>,
    pub global_cooldown_started_at_ms: Option<u64>,
    pub runes: Option<Vec<RuneState>>,
    pub combo_points: BTreeMap<EntityId, u8>,
    /// The latest eligible warrior combo-point packet, scoped to a single target.
    #[serde(default)]
    pub overpower_combo: Option<(EntityId, u64)>,
    /// Prevent reusing a proc while its server removal is still in flight.
    #[serde(default)]
    pub taste_for_blood_consumed: bool,
    pub items: BTreeSet<u32>,
    pub can_fish: bool,
    pub mounted: bool,
}
