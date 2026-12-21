use crate::{ProxyToWorker, SupervisorCommand, WorkerEvent, WorkerToProxy};
use serde::{Deserialize, Serialize};
use wow_domain::{LaneId, WorkerGeneration};

/// Compatibility of the private worker/supervisor exchange, not the CLI protocol.
pub const WORKER_PROTOCOL_VERSION: u16 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum WorkerWire {
    Hello {
        lane: LaneId,
        generation: WorkerGeneration,
        // A legacy binary has no version marker. Let the supervisor reject
        // it before registering the worker rather than timing out mid-session.
        #[serde(default)]
        protocol: u16,
    },
    Proxy(WorkerToProxy),
    Event(WorkerEvent),
    DebugReceipt(DebugReceiptUpdate),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SupervisorWire {
    Proxy(ProxyToWorker),
    Command(SupervisorCommand),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_worker_hello_is_readable_but_unversioned() {
        let hello: WorkerWire =
            serde_json::from_str(r#"{"Hello":{"lane":4,"generation":2}}"#).unwrap();
        assert!(matches!(hello, WorkerWire::Hello { protocol: 0, .. }));
        assert_ne!(WORKER_PROTOCOL_VERSION, 0);
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugReceiptUpdate {
    pub request_id: u64,
    pub status: String,
    pub reason: String,
    pub terminal: bool,
}
