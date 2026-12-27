use wow_domain::{
    ActionId, ActivationStage, DebugGameplayRequest, Mission, MissionId, MovementEpoch,
    OwnershipGeneration, PauseReasons, ProposedAction, RequestId,
};
use wow_state::ProtocolObservation;
pub enum LaneMessage {
    Observation(ProtocolObservation),
    LootPhysicalState(wow_control_proto::LootPhysicalSnapshot),
    LootQueueBinding(wow_control_proto::LootQueueBinding),
    LootSemantic(wow_control_proto::LootSemanticEvent),
    TrainerAdmission(wow_control_proto::TrainerAdmissionEvent),
    Propose(ProposedAction),
    DebugAction(DebugGameplayRequest),
    DebugTransportResult {
        action: ActionId,
        accepted: bool,
    },
    ReplaceMission(Mission),
    DefaultHeadlessMission {
        character_guid: u64,
        mission_id: MissionId,
    },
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
        world_transfer_held: bool,
    },
    MovementFence(MovementEpoch),
    ForgetReconnectMemory(RequestId),
    Shutdown,
}
