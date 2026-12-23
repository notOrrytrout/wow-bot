use serde::{Deserialize, Serialize};
use wow_domain::{EntityId, Vec3};

/// Server-declared game-object transport category. Static transports include
/// elevators; motion transports include boats and zeppelins.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum TransportKind {
    Static,
    Mobile,
}

/// Raw server transport metadata, not evidence that the deck is at a stop.
/// A static transport's reported position may be its stationary base. A mobile
/// transport's position may be a cached snapshot. Neither a path timer nor a
/// game-object state by itself establishes a stable platform or a safe crossing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TransportSource {
    pub kind: TransportKind,
    pub game_object_state: Option<u8>,
    pub path_progress_ms: Option<u32>,
}

/// Authoritative passenger state from a parsed movement observation.
/// Missing transport identity or relative coordinates stay missing; consumers
/// must not infer them from world positions.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TransportState {
    pub attached: Option<bool>,
    pub transport: Option<EntityId>,
    pub relative_position: Option<Vec3>,
    pub relative_orientation: Option<f32>,
    pub transport_time: Option<u32>,
}

impl TransportState {
    pub fn has_authoritative_attachment(&self, transport: EntityId) -> bool {
        transport.0 != 0
            && self.attached == Some(true)
            && self.transport == Some(transport)
            && self.relative_position.is_some_and(Vec3::is_finite)
            && self.relative_orientation.is_some_and(f32::is_finite)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_zero_transport_guid_never_establishes_attachment() {
        let mut state = TransportState {
            attached: Some(true),
            transport: Some(EntityId(0)),
            relative_position: Some(Vec3::default()),
            relative_orientation: Some(0.0),
            transport_time: Some(7),
        };
        assert!(!state.has_authoritative_attachment(EntityId(0)));
        state.transport = Some(EntityId(12));
        assert!(state.has_authoritative_attachment(EntityId(12)));
    }
}
