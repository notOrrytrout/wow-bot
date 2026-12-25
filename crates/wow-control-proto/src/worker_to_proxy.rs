use serde::{Deserialize, Serialize};
use wow_domain::{MovementEpoch, MovementId, RequestId, SendableAction, Vec3};
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemoryForgetOutcome {
    DurableCleared,
    LocalOnlyUnavailable,
    LocalOnlyNoCharacter,
    LocalOnlyFailed,
    NotConfirmed,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WorkerToProxy {
    Ready,
    Action(SendableAction),
    Movement {
        movement: MovementId,
        epoch: MovementEpoch,
        destination: Vec3,
    },
    StopMovement {
        movement: MovementId,
        epoch: MovementEpoch,
    },
    QuerySession,
    ShutdownAck,
    ReconnectMemoryForgotten(RequestId, MemoryForgetOutcome),
}
