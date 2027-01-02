use serde::{Deserialize, Serialize};
use wow_domain::{
    AccountId, ActionId, EntityId, GameplayCommand, LaneId, MissionId, MovementEpoch,
    OwnershipGeneration, RequestId, ValidityStamp, WorkerGeneration,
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
/// Exact class/profession TrainerBuy admission identity. A queue binding is
/// not a socket write; terminal writer evidence is not server purchase proof.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrainerAdmissionKey {
    pub account: AccountId,
    pub lane: LaneId,
    pub worker: WorkerGeneration,
    pub writer: u64,
    pub world: u64,
    pub owner: OwnershipGeneration,
    pub epoch: MovementEpoch,
    pub action: ActionId,
    pub sequence: u64,
    pub trainer: EntityId,
    pub spell: u32,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TrainerAdmissionPhase {
    Queued,
    RejectedBeforeQueue,
    RejectedBeforeWrite,
    Written,
    Unknown,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrainerAdmissionEvent {
    pub key: TrainerAdmissionKey,
    pub phase: TrainerAdmissionPhase,
}

/// Exact currently supported physical loot-request classes. This is not a
/// spell success, inventory observation, or semantic action outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PhysicalLootKind {
    Direct,
    ObjectUse,
    FishingBobber,
    Resource,
    Skin,
    QuestObject,
    Processing { loot_type: u8 },
}

impl PhysicalLootKind {
    /// Supported stock/configured same-target open responses. A zero type is
    /// a separate initial rejection, not an opened window. Direct type 6
    /// needs authoritative skin-loot context that is not currently projected.
    pub fn supports_open_type(self, loot_type: u8) -> bool {
        use PhysicalLootKind as K;
        match self {
            K::Direct => loot_type == 1,
            K::ObjectUse => matches!(loot_type, 1 | 3),
            K::FishingBobber => loot_type == 3,
            K::Resource | K::Skin | K::QuestObject => loot_type == 6,
            K::Processing {
                loot_type: expected,
            } => matches!(expected, 4 | 7 | 8) && loot_type == expected,
        }
    }
}

pub fn physical_loot_request(command: &GameplayCommand) -> Option<(EntityId, PhysicalLootKind)> {
    use PhysicalLootKind as K;
    Some(match command {
        GameplayCommand::Loot(target) => (*target, K::Direct),
        GameplayCommand::UseGameObject(target) => (*target, K::ObjectUse),
        GameplayCommand::UseFishingBobber(target) => (*target, K::FishingBobber),
        GameplayCommand::GatherResource { target, .. } => (*target, K::Resource),
        GameplayCommand::SkinCorpse { target, .. } => (*target, K::Skin),
        GameplayCommand::CastGameObject {
            spell,
            target,
            report_use: true,
        } if *spell == wow_domain::QUEST_ITEM_GAMEOBJECT_OPEN_SPELL_ID => (*target, K::QuestObject),
        GameplayCommand::ProcessProfessionItem {
            selection,
            operation,
        } => (
            selection.item_guid,
            K::Processing {
                loot_type: operation.loot_type(),
            },
        ),
        _ => return None,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalLootLease {
    pub target: EntityId,
    pub kind: PhysicalLootKind,
    pub action: Option<ActionId>,
    pub sequence: Option<u64>,
    pub action_worker: Option<WorkerGeneration>,
    pub owner: OwnershipGeneration,
    pub epoch: MovementEpoch,
    pub world: u64,
    pub response_seen: bool,
    pub opened: bool,
    pub release_written: bool,
    pub release_ambiguous: bool,
    pub quarantined: bool,
    pub authority_retired: bool,
    pub manual_ambiguous: bool,
}
impl PhysicalLootLease {
    /// A published lease is a real, unsettled wire request. A local receipt
    /// deadline cannot establish that the realm closed it, even for an object use.
    pub fn blocks_taxi(self) -> bool {
        true
    }
}

/// Latest proxy-local physical state, independent of worker semantic intent.
/// The revision is lane-local and never a server or gameplay generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LootPhysicalSnapshot {
    pub account: AccountId,
    pub lane: LaneId,
    pub worker: WorkerGeneration,
    pub revision: u64,
    pub writer: u64,
    pub active: bool,
    pub lease: Option<PhysicalLootLease>,
}

/// Exact actor admission key. These fields describe the local proxy queue,
/// not a realm action identifier or a successful upstream write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LootAdmissionKey {
    pub account: AccountId,
    pub lane: LaneId,
    pub worker: WorkerGeneration,
    pub writer: u64,
    pub world: u64,
    pub owner: OwnershipGeneration,
    pub epoch: MovementEpoch,
    pub action: ActionId,
    pub sequence: u64,
    pub target: EntityId,
    pub kind: PhysicalLootKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LootQueueBinding {
    pub key: LootAdmissionKey,
    // Exact stamp submitted by the worker. The proxy does not claim to
    // validate its mission, permission or authoritative state revision.
    pub submitted_stamp: ValidityStamp,
}

/// Ordered exact local loot evidence. No phase asserts item or quest
/// credit; actual inventory and quest observations remain separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LootInitialRejection {
    TypeZero { error: Option<u8> },
    ReleaseForm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LootSemanticPhase {
    PrimaryWritten {
        physical_revision: u64,
    },
    RejectedBeforeWrite,
    PrimaryUnknown,
    OpenObserved {
        physical_revision: u64,
        loot_type: u8,
    },
    InitialRejected {
        physical_revision: u64,
        form: LootInitialRejection,
    },
    Closed {
        physical_revision: u64,
        collection_complete: bool,
    },
    AuthorityRevoked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LootSemanticEvent {
    pub key: LootAdmissionKey,
    pub phase: LootSemanticPhase,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ProxyToWorker {
    Observation(Box<ProtocolObservation>),
    LootPhysicalState(LootPhysicalSnapshot),
    LootSemantic(LootSemanticEvent),
    TrainerAdmission(TrainerAdmissionEvent),
    OwnershipChanged(OwnershipSnapshot),
    MovementFence(MovementEpoch),
    ActionResult {
        action: ActionId,
        result: ActionTransportResult,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loot_admission: Option<LootQueueBinding>,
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
    fn environmental_damage_wire_roundtrip_preserves_server_event() {
        use wow_state::environmental_damage::{EnvironmentalDamage, EnvironmentalDamageKind};
        let damage = EnvironmentalDamage {
            victim: EntityId(42),
            kind: EnvironmentalDamageKind::Fire,
            amount: 12,
            absorbed: 2,
            resisted: 3,
            map: 1,
            observed_at_ms: 101,
        };
        let wire = ProxyToWorker::observation(ProtocolObservation::EnvironmentalDamage(damage));
        let json = serde_json::to_string(&wire).unwrap();
        assert!(matches!(
            serde_json::from_str::<ProxyToWorker>(&json).unwrap(),
            ProxyToWorker::Observation(value)
                if matches!(*value, ProtocolObservation::EnvironmentalDamage(received) if received == damage)
        ));
        assert_eq!(crate::WORKER_PROTOCOL_VERSION, 17);
    }

    #[test]
    fn trainer_admission_wire_roundtrip_preserves_exact_phase_and_scope() {
        let key = TrainerAdmissionKey {
            account: AccountId(1),
            lane: LaneId(2),
            worker: WorkerGeneration(3),
            writer: 4,
            world: 5,
            owner: OwnershipGeneration(6),
            epoch: MovementEpoch(7),
            action: ActionId(8),
            sequence: 9,
            trainer: EntityId(10),
            spell: 116,
        };
        for phase in [
            TrainerAdmissionPhase::Queued,
            TrainerAdmissionPhase::RejectedBeforeQueue,
            TrainerAdmissionPhase::RejectedBeforeWrite,
            TrainerAdmissionPhase::Written,
            TrainerAdmissionPhase::Unknown,
        ] {
            let event = TrainerAdmissionEvent { key, phase };
            let encoded = serde_json::to_string(&ProxyToWorker::TrainerAdmission(event)).unwrap();
            assert!(
                matches!(serde_json::from_str::<ProxyToWorker>(&encoded).unwrap(),
                ProxyToWorker::TrainerAdmission(value) if value==event)
            );
        }
    }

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
    fn same_tick_manual_landing_roundtrips_only_as_fenced_local_evidence() {
        use wow_domain::{EntityId, WorldPosition};
        use wow_state::{LocalMovementPrediction, position::MovementProvenance};
        let position = WorldPosition::default();
        let prediction = LocalMovementPrediction {
            source: MovementProvenance::PlayerPrediction,
            owner: OwnershipGeneration(4),
            epoch: MovementEpoch(6),
            mover: EntityId(1),
            client_time: 41,
            observation: ProtocolObservation::ManualFallLandWritten {
                position,
                moving: false,
                flags: 0,
                client_time: 41,
            },
        };
        let wire = ProxyToWorker::observation(ProtocolObservation::MovementPrediction(Box::new(
            prediction,
        )));
        let json = serde_json::to_string(&wire).unwrap();
        assert!(
            matches!(serde_json::from_str::<ProxyToWorker>(&json).unwrap(), ProxyToWorker::Observation(value)
            if matches!(&*value, ProtocolObservation::MovementPrediction(pred)
                if pred.position() == Some(position) && pred.source == MovementProvenance::PlayerPrediction
                    && pred.owner == OwnershipGeneration(4) && pred.epoch == MovementEpoch(6)
                    && matches!(pred.observation, ProtocolObservation::ManualFallLandWritten{client_time:41, flags:0,..})))
        );
    }

    #[test]
    fn owned_stop_write_roundtrips_exact_local_evidence() {
        use wow_domain::{ActionId, EntityId, WorldPosition};
        use wow_state::{LocalMovementPrediction, position::MovementProvenance};
        let position = WorldPosition::default();
        let prediction = LocalMovementPrediction {
            source: MovementProvenance::BotPrediction,
            owner: OwnershipGeneration(4),
            epoch: MovementEpoch(6),
            mover: EntityId(1),
            client_time: 8,
            observation: ProtocolObservation::StopWritten {
                action: ActionId(91),
                mover: EntityId(1),
                position,
                flags: 2,
                client_time: 8,
            },
        };
        let wire = ProxyToWorker::observation(ProtocolObservation::MovementPrediction(Box::new(
            prediction,
        )));
        let json = serde_json::to_string(&wire).unwrap();
        assert!(
            matches!(serde_json::from_str::<ProxyToWorker>(&json).unwrap(),
            ProxyToWorker::Observation(value) if matches!(&*value, ProtocolObservation::MovementPrediction(pred)
                if pred.position() == Some(position) && matches!(pred.observation, ProtocolObservation::StopWritten { action: ActionId(91), flags: 2, client_time: 8, .. })))
        );
    }

    #[test]
    fn loot_release_keeps_exact_local_action_identity() {
        let wire = ProxyToWorker::observation(ProtocolObservation::LootReleasedWithoutWindow {
            target: wow_domain::EntityId(42),
            action: wow_domain::ActionId(91),
        });
        let json = serde_json::to_string(&wire).unwrap();
        assert!(
            matches!(serde_json::from_str::<ProxyToWorker>(&json).unwrap(), ProxyToWorker::Observation(value)
            if matches!(*value, ProtocolObservation::LootReleasedWithoutWindow { target: wow_domain::EntityId(42), action: wow_domain::ActionId(91) }))
        );
        assert_eq!(crate::WORKER_PROTOCOL_VERSION, 17);
    }

    #[test]
    fn physical_loot_snapshot_roundtrips_without_becoming_semantic_observation() {
        let state = LootPhysicalSnapshot {
            account: AccountId(1),
            lane: LaneId(2),
            worker: WorkerGeneration(3),
            revision: 4,
            writer: 5,
            active: true,
            lease: Some(PhysicalLootLease {
                target: EntityId(42),
                kind: PhysicalLootKind::ObjectUse,
                action: Some(ActionId(91)),
                sequence: Some(6),
                action_worker: Some(WorkerGeneration(3)),
                owner: OwnershipGeneration(7),
                epoch: MovementEpoch(8),
                world: 9,
                response_seen: false,
                opened: false,
                release_written: false,
                release_ambiguous: false,
                quarantined: true,
                authority_retired: true,
                manual_ambiguous: false,
            }),
        };
        let json = serde_json::to_string(&ProxyToWorker::LootPhysicalState(state)).unwrap();
        assert!(
            matches!(serde_json::from_str::<ProxyToWorker>(&json).unwrap(), ProxyToWorker::LootPhysicalState(value) if value == state)
        );
        assert!(state.lease.unwrap().blocks_taxi());
        assert_eq!(crate::WORKER_PROTOCOL_VERSION, 17);
    }

    #[test]
    fn loot_queue_binding_roundtrips_exact_key_without_claiming_write() {
        let stamp = ValidityStamp {
            worker: WorkerGeneration(3),
            ownership: OwnershipGeneration(4),
            movement: MovementEpoch(5),
            ..Default::default()
        };
        let binding = LootQueueBinding {
            key: LootAdmissionKey {
                account: AccountId(1),
                lane: LaneId(2),
                worker: stamp.worker,
                writer: 6,
                world: 7,
                owner: stamp.ownership,
                epoch: stamp.movement,
                action: ActionId(8),
                sequence: 9,
                target: EntityId(42),
                kind: PhysicalLootKind::Direct,
            },
            submitted_stamp: stamp,
        };
        let wire = ProxyToWorker::ActionResult {
            action: ActionId(8),
            result: ActionTransportResult::Accepted,
            loot_admission: Some(binding),
        };
        let json = serde_json::to_string(&wire).unwrap();
        assert!(
            matches!(serde_json::from_str::<ProxyToWorker>(&json).unwrap(),
            ProxyToWorker::ActionResult {action:ActionId(8),result:ActionTransportResult::Accepted,loot_admission:Some(value)} if value==binding)
        );
        assert_eq!(crate::WORKER_PROTOCOL_VERSION, 17);
    }

    #[test]
    fn loot_semantic_event_roundtrip_keeps_exact_phase_and_identity() {
        let key = LootAdmissionKey {
            account: AccountId(1),
            lane: LaneId(2),
            worker: WorkerGeneration(3),
            writer: 4,
            world: 5,
            owner: OwnershipGeneration(6),
            epoch: MovementEpoch(7),
            action: ActionId(8),
            sequence: 9,
            target: EntityId(42),
            kind: PhysicalLootKind::Direct,
        };
        for phase in [
            LootSemanticPhase::PrimaryWritten {
                physical_revision: 10,
            },
            LootSemanticPhase::RejectedBeforeWrite,
            LootSemanticPhase::PrimaryUnknown,
            LootSemanticPhase::OpenObserved {
                physical_revision: 11,
                loot_type: 1,
            },
            LootSemanticPhase::InitialRejected {
                physical_revision: 12,
                form: LootInitialRejection::ReleaseForm,
            },
            LootSemanticPhase::InitialRejected {
                physical_revision: 12,
                form: LootInitialRejection::TypeZero { error: Some(12) },
            },
            LootSemanticPhase::Closed {
                physical_revision: 12,
                collection_complete: false,
            },
            LootSemanticPhase::AuthorityRevoked,
        ] {
            let event = LootSemanticEvent { key, phase };
            let json = serde_json::to_string(&ProxyToWorker::LootSemantic(event)).unwrap();
            assert!(
                matches!(serde_json::from_str::<ProxyToWorker>(&json).unwrap(),ProxyToWorker::LootSemantic(value) if value==event)
            );
        }
        assert_eq!(crate::WORKER_PROTOCOL_VERSION, 17);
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
