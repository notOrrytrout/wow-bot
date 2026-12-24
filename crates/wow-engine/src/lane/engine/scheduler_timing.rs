use super::{DiagnosticStream, LaneEngine};
use std::time::{Duration, Instant};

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

#[derive(Debug, PartialEq, Eq)]
struct DeadlineSample {
    gate: &'static str,
    configured_wait_ms: Option<u128>,
    overshoot_ms: u128,
    wake_source: WakeSource,
}

impl DeadlineSample {
    fn as_json(&self) -> serde_json::Value {
        let wake_source = wake_source_label(self.wake_source);
        serde_json::json!({
            "gate": self.gate,
            "configured_wait_ms": self.configured_wait_ms,
            "elapsed_ms": self.configured_wait_ms.map(|base| base.saturating_add(self.overshoot_ms)),
            "overshoot_ms": self.overshoot_ms,
            "wake_source": wake_source,
        })
    }
}

fn expiry_sample(
    gate: &'static str,
    configured_wait: Option<Duration>,
    deadline: Instant,
    observed: Instant,
    wake_source: WakeSource,
) -> Option<DeadlineSample> {
    Some(DeadlineSample {
        gate,
        configured_wait_ms: configured_wait.map(|duration| duration.as_millis()),
        overshoot_ms: observed.checked_duration_since(deadline)?.as_millis(),
        wake_source,
    })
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

    pub(super) fn record_scheduler_deadline(
        &self,
        gate: &'static str,
        configured_wait: Option<Duration>,
        deadline: Instant,
        observed: Instant,
    ) {
        if let Some(sample) =
            expiry_sample(gate, configured_wait, deadline, observed, self.wake_source)
        {
            self.diagnostic(
                DiagnosticStream::Transition,
                "scheduler_deadline_observed",
                sample.as_json(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_only_at_or_after_the_existing_deadline() {
        let now = Instant::now();
        let wait = Duration::from_millis(250);
        let deadline = now + wait;
        assert!(
            expiry_sample(
                "quest_combat_cycle",
                Some(wait),
                deadline,
                now,
                WakeSource::MissionTick
            )
            .is_none()
        );
        let sample = expiry_sample(
            "quest_combat_cycle",
            Some(wait),
            deadline,
            deadline + Duration::from_millis(23),
            WakeSource::Observation,
        )
        .unwrap();
        assert_eq!(
            sample.as_json(),
            serde_json::json!({
                "gate":"quest_combat_cycle", "configured_wait_ms":250, "elapsed_ms":273, "overshoot_ms":23, "wake_source":"observation"
            })
        );
        let sample =
            expiry_sample("facing", None, deadline, deadline, WakeSource::Unknown).unwrap();
        assert_eq!(sample.overshoot_ms, 0);
        assert_eq!(sample.wake_source, WakeSource::Unknown);
    }
}
