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

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{
        ActionId, EntityId, GameplayCommand, OwnedStopScope, PlanOrigin, TaskId, ValidatedAction,
        ValidityStamp,
    };

    #[test]
    fn owned_stop_scope_keeps_optional_wire_shape() {
        let unscoped = SendableAction::from_validated(ValidatedAction {
            id: ActionId(11),
            task: TaskId(12),
            origin: PlanOrigin::Recovery,
            stamp: ValidityStamp::default(),
            command: GameplayCommand::StopMovement,
        });
        let legacy = serde_json::to_value(WorkerToProxy::Action(unscoped.clone())).unwrap();
        assert!(legacy["Action"].get("owned_stop_scope").is_none());
        let scope = OwnedStopScope {
            player: EntityId(17),
            map: 3,
        };
        let scoped =
            serde_json::to_value(WorkerToProxy::Action(unscoped.with_owned_stop_scope(scope)))
                .unwrap();
        assert_eq!(
            scoped["Action"]["owned_stop_scope"],
            serde_json::json!({"player": 17, "map": 3})
        );
        let WorkerToProxy::Action(decoded) = serde_json::from_value(scoped).unwrap() else {
            panic!("expected exact action");
        };
        assert_eq!(decoded.command(), &GameplayCommand::StopMovement);
        assert_eq!(decoded.owned_stop_scope(), Some(scope));
        let WorkerToProxy::Action(decoded) = serde_json::from_value(legacy).unwrap() else {
            panic!("expected unscoped action");
        };
        assert_eq!(decoded.owned_stop_scope(), None);
    }
}
