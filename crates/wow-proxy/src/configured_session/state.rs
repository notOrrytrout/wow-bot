use crate::{
    configured_session::player::PlayerPresence,
    ownership::{AccountOwnership, AttendedControlState, ControlMode},
};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use wow_domain::{AccountId, LaneId, RequestId, WorkerGeneration};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManualAirborneSample {
    pub mover: wow_domain::EntityId,
    pub map: u32,
    pub client_time: u32,
    pub world: u64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ManualAirborneHold {
    pub sample: ManualAirborneSample,
    pub owner: wow_domain::OwnershipGeneration,
    pub epoch: wow_domain::MovementEpoch,
    pub started: Instant,
    pub diagnosed: bool,
    // Only an actual successful player write can supply this ordered fence.
    pub written: Option<(super::actor::WriterSessionId, u64, bool)>,
}

pub struct ConfiguredSessionState {
    pub account: AccountId,
    pub lane: LaneId,
    pub worker: Option<WorkerGeneration>,
    pub ownership: AccountOwnership,
    pub player: PlayerPresence,
    pub upstream_connected: bool,
    pub world_authoritative: bool,
    pub world_transfer_held: bool,
    pub(super) manual_airborne: Option<ManualAirborneHold>,
    pub(super) manual_airborne_intent: Option<ManualAirborneHold>,
    pub(super) observed_character: Option<wow_domain::EntityId>,
    pub(super) observed_player_map: Option<u32>,
    pub worker_running: bool,
    pub(super) forget_sequence: u64,
    pub(super) pending_forget: Option<(
        RequestId,
        oneshot::Sender<wow_control_proto::MemoryForgetOutcome>,
    )>,
}
impl ConfiguredSessionState {
    /// Human movement immediately fences bot movement, but preserves the
    /// existing idle handback when assistance was enabled. Repeated input
    /// refreshes the idle window without changing the movement epoch.
    pub(super) fn take_manual_movement(&mut self, now: Instant) -> bool {
        self.player.moved(now);
        let owner = self.ownership.snapshot();
        if owner.mode == ControlMode::Manual
            && !owner.transitioning()
            && matches!(
                owner.attended_control,
                AttendedControlState::PlayerAttachedManualOff
                    | AttendedControlState::PlayerAttachedBotOnUserMoving
            )
        {
            return false;
        }
        if self.player.explicit_manual_off {
            self.ownership.player_attached_manual_off();
        } else {
            self.ownership.player_movement_takeover();
        }
        true
    }

    pub fn new(account: AccountId, lane: LaneId, worker: Option<WorkerGeneration>) -> Self {
        Self {
            account,
            lane,
            worker,
            ownership: AccountOwnership::default(),
            player: PlayerPresence::new(Duration::from_secs(2)),
            upstream_connected: false,
            world_authoritative: false,
            world_transfer_held: false,
            manual_airborne: None,
            manual_airborne_intent: None,
            observed_character: None,
            observed_player_map: None,
            worker_running: worker.is_some(),
            forget_sequence: 0,
            pending_forget: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::ClientKind;

    #[test]
    fn manual_movement_fences_bot_until_true_idle() {
        let now = Instant::now();
        let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), None);
        state.player.bot_on();
        state.ownership.player_attached_bot_on();
        let before = state.ownership.snapshot();
        assert!(state.take_manual_movement(now));
        let manual = state.ownership.snapshot();
        assert!(manual.permits(ClientKind::Player));
        assert!(!manual.permits(ClientKind::Bot));
        assert!(manual.bot_assistance_armed());
        assert_ne!(before.movement_epoch, manual.movement_epoch);
        assert!(
            !state
                .player
                .should_resume(now + Duration::from_millis(1999))
        );
        assert!(!state.player.operator_manual_off);
        assert!(!state.take_manual_movement(now + Duration::from_secs(1)));
        let repeated = state.ownership.snapshot();
        assert_eq!(repeated.generation, manual.generation);
        assert_eq!(repeated.movement_epoch, manual.movement_epoch);
        assert_eq!(repeated, manual);
        assert!(!state.player.should_resume(now + Duration::from_secs(2)));
        assert!(state.player.should_resume(now + Duration::from_secs(3)));
        let ticket = state.ownership.begin(ControlMode::Bot);
        assert!(state.ownership.commit(ticket));
        assert!(state.ownership.snapshot().bot_allowed());
    }

    #[test]
    fn manual_input_invalidates_pending_bot_handoff() {
        let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), None);
        state.ownership.player_attached_manual_off();
        state.player.bot_on();
        let pending = state.ownership.begin(ControlMode::Bot);
        assert!(state.take_manual_movement(Instant::now()));
        assert!(!state.ownership.commit(pending));
        assert!(state.ownership.snapshot().permits(ClientKind::Player));
    }

    #[test]
    fn manual_login_movement_does_not_change_logout_policy() {
        let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), None);
        state.ownership.player_attached_manual_off();
        state.player.enter_attended_manual();
        assert!(!state.take_manual_movement(Instant::now()));
        assert!(!state.player.operator_manual_off);
        assert!(!state.player.idle_resume_armed);
    }
}
