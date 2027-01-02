use crate::{
    auras::AuraState, battleground::BattlegroundState, capabilities::CapabilityState,
    control::ControlState, desync::DesyncState, entities::Entities, group::GroupState,
    inventory::InventoryState, life::LifeState, pets::PetState, position::PositionState,
    professions::ProfessionState, quests::QuestState, session::SessionState, trainer::TrainerState,
    transport::TransportState,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wow_domain::{EntityId, StateRevision};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveCastState {
    pub spell: u32,
    pub started_at_ms: u64,
    pub ends_at_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AuthoritativeState {
    pub auras: AuraState,
    #[serde(default)]
    pub battleground: BattlegroundState,
    pub revision: StateRevision,
    pub session: SessionState,
    #[serde(default)]
    pub taxi: crate::taxi::TaxiState,
    pub position: PositionState,
    #[serde(default)]
    pub transport: TransportState,
    pub entities: Entities,
    pub inventory: InventoryState,
    pub life: LifeState,
    pub quests: QuestState,
    pub professions: ProfessionState,
    #[serde(default)]
    pub trainer: TrainerState,
    pub pet: PetState,
    #[serde(default)]
    pub totems: crate::totems::TotemState,
    pub group: GroupState,
    pub capabilities: CapabilityState,
    pub control: ControlState,
    pub desync: DesyncState,
    #[serde(default)]
    pub active_casts: BTreeMap<EntityId, ActiveCastState>,
    /// Server-observed hostile players that directly targeted this character
    /// during ongoing combat. Not evidence of a damage packet.
    #[serde(default)]
    pub observed_pvp_pressure: std::collections::BTreeSet<EntityId>,
    /// Latest exact server combat-log event in this character/world scope.
    /// Do not use this historical observation as current hazard geometry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_environmental_damage: Option<crate::environmental_damage::EnvironmentalDamage>,
}

impl AuthoritativeState {
    /// A cached cast is actionable only until its server-observed end time.
    /// A missing finish observation must not keep the player busy forever.
    pub fn active_cast_at(&self, caster: EntityId, now_ms: u64) -> Option<&ActiveCastState> {
        self.active_casts
            .get(&caster)
            .filter(|cast| cast.ends_at_ms > now_ms)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cast_readiness_ignores_cached_cast_at_its_observed_deadline() {
        let caster = EntityId(1);
        let mut state = AuthoritativeState::default();
        state.active_casts.insert(
            caster,
            ActiveCastState {
                spell: 42,
                started_at_ms: 500,
                ends_at_ms: 1000,
            },
        );
        assert!(state.active_cast_at(caster, 999).is_some());
        assert!(state.active_cast_at(caster, 1000).is_none());
        assert!(state.active_cast_at(EntityId(2), 999).is_none());
    }
}
