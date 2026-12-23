use crate::position::MovementProvenance;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use wow_domain::{EntityId, WorldPosition};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ControlState {
    /// Current server-authoritative mover controlled by the player. `None` means
    /// normal player movement. This is populated from UNIT_FIELD_CHARM and
    /// related authoritative object state.
    pub mover: Option<EntityId>,
    pub mover_position: Option<WorldPosition>,
    #[serde(default)]
    pub position_provenance: MovementProvenance,
    pub movement_flags: u32,
    /// Abilities exposed by the controlled-unit/vehicle action bar.
    pub abilities: BTreeSet<u32>,
}

impl ControlState {
    pub fn active_position(&self, player: Option<WorldPosition>) -> Option<WorldPosition> {
        match self.mover {
            Some(_) => self.mover_position,
            None => player,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::Vec3;

    #[test]
    fn controlled_mover_never_uses_the_player_position_as_its_own() {
        let player = Some(WorldPosition {
            map: 1,
            point: Vec3::new(1.0, 2.0, 3.0),
            orientation: 0.0,
        });
        let mover_pos = Some(WorldPosition {
            map: 2,
            point: Vec3::new(3.0, 2.0, 1.0),
            orientation: 1.0,
        });
        let mut control = ControlState {
            mover: Some(EntityId(7)),
            ..Default::default()
        };
        assert_eq!(control.active_position(player), None);
        control.mover_position = mover_pos;
        assert_eq!(control.active_position(player), mover_pos);
        control.mover = None;
        assert_eq!(control.active_position(player), player);
    }
}
