use std::time::Duration;
use tokio::{
    sync::{mpsc, watch},
    time::timeout,
};
use wow_control_proto::SupervisorCommand;
use wow_domain::{LaneId, PauseReasons};

#[derive(Clone)]
pub struct ControlService {
    tx: mpsc::Sender<SupervisorCommand>,
}
impl ControlService {
    pub fn new(tx: mpsc::Sender<SupervisorCommand>) -> Self {
        Self { tx }
    }
    pub async fn submit(&self, c: SupervisorCommand) -> Result<(), String> {
        self.tx
            .send(c)
            .await
            .map_err(|_| "control channel closed".into())
    }
    pub fn try_submit(&self, c: SupervisorCommand) -> Result<(), String> {
        self.tx
            .try_send(c)
            .map_err(|e| format!("worker command queue unavailable: {e}"))
    }
}

/// Observable state of the local pause command channel, not worker readiness,
/// application of a command, available capacity, or a health guarantee.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PauseRouteState {
    Missing,
    Closed,
    Open,
}
impl PauseRouteState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Closed => "closed",
            Self::Open => "open",
        }
    }
}
pub fn operator_pause_route_state(
    route: Option<&mpsc::Sender<SupervisorCommand>>,
) -> PauseRouteState {
    match route {
        None => PauseRouteState::Missing,
        Some(route) if route.is_closed() => PauseRouteState::Closed,
        Some(_) => PauseRouteState::Open,
    }
}

/// Admission failed: an absent, closed or saturated lane must not report success.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PauseDispatchUnavailable;

/// Queue an explicit operator pause/resume update for the selected lane only.
/// Success is channel admission, not evidence that the worker applied it.
pub async fn queue_operator_pause(
    route: Option<&mpsc::Sender<SupervisorCommand>>,
    lane: LaneId,
    paused: bool,
    deadline: Duration,
) -> Result<(), PauseDispatchUnavailable> {
    if operator_pause_route_state(route) != PauseRouteState::Open {
        return Err(PauseDispatchUnavailable);
    }
    let route = route.ok_or(PauseDispatchUnavailable)?;
    let service = ControlService::new(route.clone());
    let (set, clear) = if paused {
        (PauseReasons::OPERATOR, PauseReasons::empty())
    } else {
        (PauseReasons::empty(), PauseReasons::OPERATOR)
    };
    timeout(
        deadline,
        service.submit(SupervisorCommand::UpdatePause { lane, set, clear }),
    )
    .await
    .map_err(|_| PauseDispatchUnavailable)?
    .map_err(|_| PauseDispatchUnavailable)
}

pub struct LaneControlState {
    pub pause_tx: watch::Sender<PauseReasons>,
    pub lane: LaneId,
}
impl LaneControlState {
    pub fn set_pause(&self, reasons: PauseReasons) {
        self.pause_tx.send_replace(reasons);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn route_observation_distinguishes_missing_closed_and_open_without_readiness_claim() {
        let (sender, receiver) = mpsc::channel(1);
        assert_eq!(operator_pause_route_state(None), PauseRouteState::Missing);
        assert_eq!(
            operator_pause_route_state(Some(&sender)),
            PauseRouteState::Open
        );
        sender
            .try_send(SupervisorCommand::StopLane(LaneId(1)))
            .unwrap();
        assert_eq!(
            operator_pause_route_state(Some(&sender)),
            PauseRouteState::Open
        );
        drop(receiver);
        assert_eq!(
            operator_pause_route_state(Some(&sender)),
            PauseRouteState::Closed
        );
    }

    #[tokio::test]
    async fn missing_and_closed_worker_routes_never_acknowledge_pause_or_resume() {
        let (closed, receiver) = mpsc::channel(1);
        drop(receiver);
        for paused in [true, false] {
            for route in [None, Some(&closed)] {
                assert_eq!(
                    queue_operator_pause(route, LaneId(1), paused, Duration::from_millis(10)).await,
                    Err(PauseDispatchUnavailable)
                );
            }
        }
    }

    #[tokio::test]
    async fn timed_out_pause_cannot_arrive_later_when_capacity_returns() {
        let (sender, mut receiver) = mpsc::channel(1);
        sender
            .try_send(SupervisorCommand::StopLane(LaneId(1)))
            .unwrap();
        assert_eq!(
            queue_operator_pause(Some(&sender), LaneId(1), true, Duration::from_millis(5)).await,
            Err(PauseDispatchUnavailable)
        );
        assert!(matches!(
            receiver.try_recv(),
            Ok(SupervisorCommand::StopLane(LaneId(1)))
        ));
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn successful_admission_only_changes_the_operator_reason() {
        let (sender, mut receiver) = mpsc::channel(1);
        for paused in [true, false] {
            assert_eq!(
                queue_operator_pause(Some(&sender), LaneId(2), paused, Duration::from_secs(1))
                    .await,
                Ok(())
            );
            assert!(
                matches!(receiver.try_recv(), Ok(SupervisorCommand::UpdatePause { lane: LaneId(2), set, clear }) if
                if paused { set == PauseReasons::OPERATOR && clear.is_empty() } else { set.is_empty() && clear == PauseReasons::OPERATOR })
            );
        }
    }
}
