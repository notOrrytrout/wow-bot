use wow_domain::{
    ActionId, ActivationStage, DebugGameplayRequest, Mission, MovementEpoch, OwnershipGeneration,
    PauseReasons, ProposedAction, RequestId,
};
use wow_state::ProtocolObservation;
pub enum LaneMessage {
    Observation(ProtocolObservation),
    Propose(ProposedAction),
    DebugAction(DebugGameplayRequest),
    DebugTransportResult {
        action: ActionId,
        accepted: bool,
    },
    ReplaceMission(Mission),
    SetPause(PauseReasons),
    UpdatePause {
        set: PauseReasons,
        clear: PauseReasons,
    },
    SetActivation(ActivationStage),
    Ownership {
        generation: OwnershipGeneration,
        movement: MovementEpoch,
        bot_allowed: bool,
    },
    MovementFence(MovementEpoch),
    ForgetReconnectMemory(RequestId),
    Shutdown,
}
