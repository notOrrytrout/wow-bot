use crate::{
    configured_session::player::PlayerPresence,
    ownership::{AccountOwnership, AttendedControlState, ControlMode},
};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;
use wow_domain::{AccountId, LaneId, RequestId, WorkerGeneration};
pub struct ConfiguredSessionState {
    pub account: AccountId,
    pub lane: LaneId,
    pub worker: Option<WorkerGeneration>,
    pub ownership: AccountOwnership,
    pub player: PlayerPresence,
    pub upstream_connected: bool,
    pub world_authoritative: bool,
    pub world_transfer_held: bool,
    pub worker_running: bool,
    pub(super) forget_sequence: u64,
    pub(super) pending_forget: Option<(RequestId, oneshot::Sender<bool>)>,
}
impl ConfiguredSessionState {
    /// Explicit human movement transfers ownership until the player explicitly
    /// enables assistance again. A manual login remains manual without changing
    /// its preexisting logout policy; repeated input does not churn fences.
    pub(super) fn take_manual_movement(&mut self, now: Instant) -> bool {
        self.player.moved(now);
        let owner = self.ownership.snapshot();
        if owner.mode == ControlMode::Manual
            && owner.attended_control == AttendedControlState::PlayerAttachedManualOff
            && !owner.transitioning()
        {
            return false;
        }
        self.player.bot_off();
        self.ownership.player_attached_manual_off();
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
    fn manual_movement_fences_bot_and_never_resumes_on_idle() {
        let now = Instant::now();
        let mut state = ConfiguredSessionState::new(AccountId(1), LaneId(1), None);
        state.player.bot_on();
        state.ownership.player_attached_bot_on();
        let before = state.ownership.snapshot();
        assert!(state.take_manual_movement(now));
        let manual = state.ownership.snapshot();
        assert!(manual.permits(ClientKind::Player));
        assert!(!manual.permits(ClientKind::Bot));
        assert!(!manual.bot_assistance_armed());
        assert_ne!(before.movement_epoch, manual.movement_epoch);
        assert!(!state.player.should_resume(now + Duration::from_secs(60)));
        assert!(state.player.operator_manual_off);
        assert!(!state.take_manual_movement(now + Duration::from_secs(1)));
        assert_eq!(state.ownership.snapshot(), manual);
        state.player.bot_on();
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
