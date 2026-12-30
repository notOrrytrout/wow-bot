use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use wow_domain::{EntityId, WorldPosition};
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum EntityKind {
    #[default]
    Unknown,
    Unit,
    Player,
    GameObject,
}
/// Conservative static NPC reaction for the observed local player.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum FactionReaction {
    #[default]
    Unknown,
    Friendly,
    Neutral,
    Hostile,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EntityState {
    pub id: EntityId,
    pub entry: u32,
    pub kind: EntityKind,
    pub name: Option<String>,
    pub position: Option<WorldPosition>,
    pub health: Option<(u32, u32)>,
    /// Server UNIT_FIELD_COMBATREACH, used to bound area spell exposure.
    #[serde(default)]
    pub combat_reach_yards: Option<f32>,
    pub power: Option<(u32, u32)>,
    pub power_type: Option<u8>,
    pub level: Option<u32>,
    pub base_health: Option<u32>,
    pub base_mana: Option<u32>,
    pub power_cost_modifiers: Option<[i32; 7]>,
    pub power_cost_multipliers: Option<[f32; 7]>,
    pub base_attack_time_ms: Option<[u32; 2]>,
    pub shapeshift_form: Option<u8>,
    pub aura_state: Option<u32>,
    /// Server-owned UnitField flags. Missing means no authoritative unit update.
    #[serde(default)]
    pub unit_flags: Option<u32>,
    /// Server-owned UnitField mount display identifier. Zero means unmounted.
    #[serde(default)]
    pub mount_display_id: Option<u32>,
    /// Server-selected self-resurrection spell, projected only for the dead local player.
    #[serde(default)]
    pub self_resurrection_spell: Option<u32>,
    /// Server-owned NPC service flags. Missing means no authoritative NPC update.
    #[serde(default)]
    pub npc_flags: Option<u32>,
    /// Movement flags from a server UPDATE_OBJECT movement block.
    #[serde(default)]
    pub movement_flags: Option<u32>,
    #[serde(default)]
    pub summoned_by: Option<EntityId>,
    pub target: Option<EntityId>,
    pub hostile: bool,
    #[serde(default)]
    pub faction_reaction: FactionReaction,
    pub interactable: bool,
    /// Stock observed ready game-object chest, not inferred from a static spawn.
    #[serde(default)]
    pub resource_node_ready: bool,
    /// Server GAMEOBJECT_DISPLAYID; unknown for non-gameobjects/missing update.
    #[serde(default)]
    pub game_object_display_id: Option<u32>,
    #[serde(default)]
    pub game_object_type: Option<u8>,
    /// Server-declared transport metadata. `position` is only the last
    /// reported reference position, not a verified current deck location.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport_source: Option<crate::transport::TransportSource>,
    /// Raw server-declared area spell object; harmfulness and caster hostility
    /// are independently classified by policy from current observations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ground_effect: Option<Box<crate::ground_effects::GroundEffectObservation>>,
}

impl EntityState {
    pub fn in_combat(&self) -> Option<bool> {
        self.unit_flags.map(|flags| flags & 0x0008_0000 != 0)
    }

    pub fn mounted(&self) -> Option<bool> {
        self.mount_display_id.map(|display| display != 0)
    }

    /// Return true only when observed health confirms that the entity is dead.
    pub fn is_dead(&self) -> bool {
        self.health.is_some_and(|(current, _)| current == 0)
    }

    /// Set health to zero and retain a valid maximum for synthesized corpse state.
    pub fn mark_dead(&mut self) {
        self.health = Some((0, self.health.map_or(1, |(_, max)| max)));
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entities(pub BTreeMap<EntityId, EntityState>);
