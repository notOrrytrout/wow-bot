use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use wow_domain::EntityId;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AuraInstance {
    pub slot: u8,
    pub spell: u32,
    pub positive: Option<bool>,
    pub caster: Option<EntityId>,
    pub max_duration_ms: Option<u32>,
    pub remaining_ms: Option<u32>,
    /// Local receive time for the server's remaining-duration sample.
    #[serde(default)]
    pub observed_at_ms: Option<u64>,
}

impl AuraInstance {
    pub fn remaining_at(&self, now_ms: u64) -> Option<u32> {
        let remaining = self.remaining_ms?;
        let elapsed = self
            .observed_at_ms
            .map(|observed_at| now_ms.saturating_sub(observed_at).min(u64::from(u32::MAX)) as u32)
            .unwrap_or_default();
        Some(remaining.saturating_sub(elapsed))
    }
}

/// Guaranteed remaining all-damage coverage for one server revision.
/// Never populate from a cast request, nominal spell amount or aura ID alone.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConfirmedProtection {
    pub owner: EntityId,
    pub revision: wow_domain::StateRevision,
    pub slot: u8,
    pub spell: u32,
    pub remaining_absorb: u32,
    pub mana_required: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AuraState {
    #[serde(default)]
    pub confirmed_protection: Option<ConfirmedProtection>,
    /// Exact Weakened Soul removals after a complete snapshot for this entity.
    #[serde(default)]
    pub weakened_soul_removed_revision: BTreeMap<EntityId, wow_domain::StateRevision>,
    #[serde(default)]
    pub full_snapshot_revision: BTreeMap<EntityId, wow_domain::StateRevision>,
    pub by_entity: BTreeMap<EntityId, BTreeMap<u8, AuraInstance>>,
}

pub const WEAKENED_SOUL: u32 = 6788;

impl AuraState {
    /// An omitted caster GUID is the stock self-cast flag.
    pub fn self_cast_auras(
        &self,
        entity: EntityId,
        spell: u32,
    ) -> impl Iterator<Item = &AuraInstance> {
        self.by_entity
            .get(&entity)
            .into_iter()
            .flat_map(|slots| slots.values())
            .filter(move |aura| aura.spell == spell && aura.caster.is_none_or(|id| id == entity))
    }

    pub fn spells(&self, entity: EntityId) -> BTreeSet<u32> {
        self.by_entity
            .get(&entity)
            .into_iter()
            .flat_map(|slots| slots.values())
            .map(|a| a.spell)
            .collect()
    }

    pub fn has_any(&self, entity: EntityId, spells: &[u32]) -> bool {
        self.by_entity
            .get(&entity)
            .is_some_and(|slots| slots.values().any(|aura| spells.contains(&aura.spell)))
    }
}
