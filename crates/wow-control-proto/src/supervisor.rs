use serde::{Deserialize, Serialize};
use wow_domain::{DebugGameplayRequest, LaneId, Mission, PauseReasons, WorkerGeneration};
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SupervisorCommand {
    StartLane(LaneId),
    StopLane(LaneId),
    ReplaceMission {
        lane: LaneId,
        mission: Mission,
    },
    SetPause {
        lane: LaneId,
        reasons: PauseReasons,
    },
    UpdatePause {
        lane: LaneId,
        set: PauseReasons,
        clear: PauseReasons,
    },
    Shutdown,
    DebugAction {
        lane: LaneId,
        request: DebugGameplayRequest,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WorkerEvent {
    Ready {
        lane: LaneId,
        generation: WorkerGeneration,
    },
    Heartbeat {
        lane: LaneId,
        generation: WorkerGeneration,
    },
    Failed {
        lane: LaneId,
        generation: WorkerGeneration,
        reason: String,
    },
    Stopped {
        lane: LaneId,
        generation: WorkerGeneration,
    },
}

/// One bounded JSON request per local connection. No gameplay packets or arbitrary chat.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorRequest {
    pub version: u8,
    pub operation: OperatorOperation,
    pub selector: Option<String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorOperation {
    Status,
    Pause,
    Resume,
    Auto,
    Manual,
    Quest,
    Clear,
    DebugAction(DebugGameplayRequest),
    ActionStatus {
        request_id: u64,
    },
    ActionHistory {
        limit: usize,
    },
    CaptureStart {
        label: Option<String>,
    },
    CaptureMark {
        label: Option<String>,
    },
    CaptureStatus,
    CaptureStop,
    AttendedChat {
        command: String,
        confirm_forget: bool,
    },
    #[cfg(debug_assertions)]
    DebugChatSay {
        text: String,
    },
    #[cfg(debug_assertions)]
    DebugGmCommand {
        command: String,
    },
}

/// Labels are bounded, single-line operator annotations, never chat commands.
pub fn valid_capture_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 96
        && label == label.trim()
        && !label.starts_with('"')
        && !label.ends_with('"')
        && !label.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::DebugGameplayAction;

    #[test]
    fn debug_action_survives_the_supervisor_worker_frame() {
        let message = crate::SupervisorWire::Command(SupervisorCommand::DebugAction {
            lane: LaneId(8),
            request: DebugGameplayRequest {
                request_id: 24,
                expires_unix_ms: 100,
                expected_run_id: "test-run".into(),
                expected_worker: WorkerGeneration(1),
                action: DebugGameplayAction::CastSelf { spell: 31 },
            },
        });
        let wire = serde_json::to_vec(&message).unwrap();
        let legacy = String::from_utf8(wire.clone())
            .unwrap()
            .replace("\"expires_unix_ms\":100,", "");
        assert!(serde_json::from_str::<crate::SupervisorWire>(&legacy).is_err());
        assert!(matches!(
            serde_json::from_slice(&wire),
            Ok(crate::SupervisorWire::Command(
                SupervisorCommand::DebugAction {
                    lane: LaneId(8),
                    request: DebugGameplayRequest {
                        request_id: 24,
                        expires_unix_ms: 100,
                        expected_run_id,
                        expected_worker: WorkerGeneration(1),
                        action: DebugGameplayAction::CastSelf { spell: 31 },
                    },
                }
            )) if expected_run_id == "test-run"
        ));
    }
}
