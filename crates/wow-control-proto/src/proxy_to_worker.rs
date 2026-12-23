use serde::{Deserialize, Serialize};
use wow_domain::{
    ActionId, MissionId, MovementEpoch, OwnershipGeneration, RequestId, WorkerGeneration,
};
use wow_state::ProtocolObservation;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ActionTransportResult {
    Accepted,
    Rejected { reason: String },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnershipSnapshot {
    pub generation: OwnershipGeneration,
    pub movement_epoch: MovementEpoch,
    pub player_present: bool,
    pub bot_allowed: bool,
    #[serde(default)]
    pub world_transfer_held: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ProxyToWorker {
    Observation(Box<ProtocolObservation>),
    OwnershipChanged(OwnershipSnapshot),
    MovementFence(MovementEpoch),
    ActionResult {
        action: ActionId,
        result: ActionTransportResult,
    },
    SessionState {
        connected: bool,
        in_world: bool,
    },
    WorkerGeneration(WorkerGeneration),
    Shutdown,
    ForgetReconnectMemory(RequestId),
    DefaultHeadlessMission {
        character_guid: u64,
        mission_id: MissionId,
    },
}

impl ProxyToWorker {
    pub fn observation(value: ProtocolObservation) -> Self {
        Self::Observation(Box::new(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observation_keeps_the_original_wire_format() {
        let json = r#"{"Observation":{"EnteredWorld":{"character_guid":1,"position":null}}}"#;
        let message = ProxyToWorker::observation(ProtocolObservation::EnteredWorld {
            character_guid: 1,
            position: None,
        });
        assert_eq!(serde_json::to_string(&message).unwrap(), json);
        assert!(matches!(
            serde_json::from_str::<ProxyToWorker>(json).unwrap(),
            ProxyToWorker::Observation(value)
                if matches!(*value, ProtocolObservation::EnteredWorld { character_guid: 1, position: None })
        ));
    }
}
