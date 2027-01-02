//! Exact inbound environmental combat-log evidence, not a health update or an area model.
use serde::{Deserialize, Serialize};
use wow_domain::EntityId;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentalDamageKind {
    Exhausted,
    Drowning,
    Fall,
    Lava,
    Slime,
    Fire,
}

impl EnvironmentalDamageKind {
    pub fn from_wire(kind: u8) -> Option<Self> {
        Some(match kind {
            0 => Self::Exhausted,
            1 => Self::Drowning,
            2 => Self::Fall,
            3 => Self::Lava,
            4 => Self::Slime,
            5 => Self::Fire,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvironmentalDamage {
    pub victim: EntityId,
    pub kind: EnvironmentalDamageKind,
    /// Damage after the server applies its absorb/resist calculations.
    pub amount: u32,
    pub absorbed: u32,
    pub resisted: u32,
    pub map: u32,
    pub observed_at_ms: u64,
}
