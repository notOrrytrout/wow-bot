use crate::{ProxyToWorker, SupervisorCommand, WorkerEvent, WorkerToProxy};
use serde::{Deserialize, Serialize};
use wow_domain::{LaneId, WorkerGeneration};

/// Compatibility of the private worker/supervisor exchange, not the CLI protocol.
pub const WORKER_PROTOCOL_VERSION: u16 = 10;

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

pub const MAX_RECEIPT_VENDOR_OFFERS: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugVendorQuote {
    pub vendor: wow_domain::EntityId,
    pub offers: Vec<wow_state::inventory::VendorOffer>,
    pub offers_truncated: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DebugReceiptUpdate {
    pub request_id: u64,
    pub status: String,
    pub reason: String,
    pub terminal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vendor_quote: Option<DebugVendorQuote>,
}
