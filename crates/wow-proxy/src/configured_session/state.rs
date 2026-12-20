use crate::{configured_session::player::PlayerPresence, ownership::AccountOwnership};
use std::time::Duration;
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
