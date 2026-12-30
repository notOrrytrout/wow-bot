use super::{DiagnosticStream, LaneEngine};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum WakeSource {
    #[default]
    Unknown,
    Snapshot,
    MissionTick,
    MovementTick,
    Observation,
    LaneMessage,
}

fn wake_source_label(wake: WakeSource) -> &'static str {
    match wake {
        WakeSource::Unknown => "unknown",
        WakeSource::Snapshot => "snapshot",
        WakeSource::MissionTick => "mission_tick",
        WakeSource::MovementTick => "movement_tick",
        WakeSource::Observation => "observation",
        WakeSource::LaneMessage => "lane_message",
    }
}

impl LaneEngine {
    /// Measure handler duration rather than infer that a nominal tick interval
    /// is an interruption guarantee. Do not log routine fast handlers.
    pub(super) fn record_slow_scheduler_handler(&self, started: Instant) {
        let elapsed = started.elapsed();
        if elapsed >= super::MOVEMENT_STEP_INTERVAL {
            self.diagnostic(
                DiagnosticStream::Transition,
                "scheduler_handler_slow",
                serde_json::json!({
                    "wake_source": wake_source_label(self.wake_source),
                    "elapsed_ms": elapsed.as_millis(),
                    "pending_lane_messages": self.rx.len(),
                    "outbound_available_capacity": self.proxy.capacity(),
                }),
            );
        }
    }
}
