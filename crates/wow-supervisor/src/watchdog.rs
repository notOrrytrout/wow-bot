//! Last observed worker heartbeat, never proof of current liveness.
use std::time::Instant;
#[derive(Clone, Debug)]
pub struct Heartbeat {
    pub last: Instant,
}
