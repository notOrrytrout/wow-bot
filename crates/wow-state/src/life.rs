use serde::{Deserialize, Serialize};
use wow_domain::{EntityId, WorldPosition};

/// Ghost aura applied by the WotLK server when a player releases their spirit.
pub const GHOST_AURA_SPELL_ID: u32 = 8326;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LifeState {
    pub corpse: Option<WorldPosition>,
    pub reclaim_ready_at_ms: u64,
    pub recovery_generation: u64,
}

/// A current server-selected option for the dead, unreleased local player.
/// Do not infer this from a spellbook, glyph, item, or remembered aura.
pub fn observed_self_resurrection(
    state: &crate::AuthoritativeState,
    player: EntityId,
) -> Option<u32> {
    if !state.session.in_world
        || state.session.character_guid != Some(player.0)
        || state.auras.has_any(player, &[GHOST_AURA_SPELL_ID])
        || state.control.mover.is_some()
        || state.transport.attached == Some(true)
        || !state
            .position
            .player
            .is_some_and(|pose| pose.point.is_finite())
    {
        return None;
    }
    let entity = state.entities.0.get(&player)?;
    (entity.kind == crate::entities::EntityKind::Player && entity.is_dead())
        .then_some(entity.self_resurrection_spell)
        .flatten()
        .filter(|spell| *spell != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entities::{EntityKind, EntityState};

    #[test]
    fn self_resurrection_observation_is_scoped_to_the_current_unreleased_player() {
        let player = EntityId(7);
        let mut state = crate::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(WorldPosition::default());
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((0, 100)),
                self_resurrection_spell: Some(20707),
                ..Default::default()
            },
        );
        assert_eq!(observed_self_resurrection(&state, player), Some(20707));
        assert_eq!(observed_self_resurrection(&state, EntityId(8)), None);
        state.transport.attached = Some(true);
        assert_eq!(observed_self_resurrection(&state, player), None);
        state.transport.attached = None;
        state.entities.0.get_mut(&player).unwrap().health = Some((1, 100));
        assert_eq!(observed_self_resurrection(&state, player), None);
    }
}
