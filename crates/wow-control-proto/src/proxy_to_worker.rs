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
    fn local_movement_prediction_roundtrips_without_becoming_a_server_observation() {
        use wow_domain::{EntityId, Vec3, WorldPosition};
        use wow_state::{LocalMovementPrediction, position::MovementProvenance};
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(1., 2., 3.),
            orientation: 1.,
        };
        let prediction = LocalMovementPrediction {
            source: MovementProvenance::BotPrediction,
            owner: OwnershipGeneration(4),
            epoch: MovementEpoch(6),
            mover: EntityId(1),
            client_time: 8,
            observation: ProtocolObservation::PlayerPosition {
                position,
                moving: true,
                flags: 1,
                client_time: 8,
            },
        };
        let wire = ProxyToWorker::observation(ProtocolObservation::MovementPrediction(Box::new(
            prediction,
        )));
        let json = serde_json::to_string(&wire).unwrap();
        assert!(
            matches!(serde_json::from_str::<ProxyToWorker>(&json).unwrap(), ProxyToWorker::Observation(value)
            if matches!(&*value, ProtocolObservation::MovementPrediction(pred) if pred.source == MovementProvenance::BotPrediction && pred.owner == OwnershipGeneration(4) && pred.epoch == MovementEpoch(6) && pred.mover == EntityId(1) && pred.position() == Some(position)))
        );
    }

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
