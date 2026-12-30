use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};
use wow_control_proto::DebugReceiptUpdate;
use wow_domain::{DebugGameplayRequest, LaneId, WorkerGeneration, time::Millis};

#[derive(Default)]
pub struct Receipts(Mutex<ReceiptState>);

#[derive(Default)]
struct ReceiptState {
    lanes: HashMap<LaneId, VecDeque<Value>>,
    retired: HashMap<LaneId, WorkerGeneration>,
}

fn prune(entries: &mut VecDeque<Value>) {
    while entries
        .iter()
        .filter(|entry| entry["terminal"] == true)
        .count()
        > 256
    {
        if let Some(index) = entries.iter().position(|entry| entry["terminal"] == true) {
            entries.remove(index);
        }
    }
}
impl Receipts {
    pub fn queue(&self, lane: LaneId, request: &DebugGameplayRequest) -> Result<(), &'static str> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Millis::wall_clock_now().0;
        if state
            .retired
            .get(&lane)
            .is_some_and(|generation| request.expected_worker <= *generation)
        {
            return Err("debug_session_changed");
        }
        let entries = state.lanes.entry(lane).or_default();
        prune(entries);
        if entries
            .iter()
            .any(|entry| entry["request_id"] == request.request_id)
        {
            return Err("duplicate_request");
        }
        if entries
            .iter()
            .filter(|entry| entry["terminal"] == false)
            .count()
            >= 64
        {
            return Err("receipt_capacity");
        }
        let action = serde_json::to_value(&request.action).unwrap_or(Value::Null);
        entries.push_back(json!({
            "request_id":request.request_id, "lane":lane, "run_id":request.expected_run_id,
            "worker_generation":request.expected_worker, "action_type":action["type"],
            "phase":"queued", "status":"queued", "terminal":false,
            "queued_unix_ms":now, "updated_unix_ms":now
        }));
        Ok(())
    }
    pub fn update(&self, lane: LaneId, worker: WorkerGeneration, update: DebugReceiptUpdate) {
        self.change(lane, worker, Some(update));
    }
    pub fn lost(&self, lane: LaneId, worker: WorkerGeneration) {
        self.change(lane, worker, None);
    }
    fn change(&self, lane: LaneId, worker: WorkerGeneration, update: Option<DebugReceiptUpdate>) {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if update.is_none() {
            state
                .retired
                .entry(lane)
                .and_modify(|retired| *retired = (*retired).max(worker))
                .or_insert(worker);
        }
        let Some(entries) = state.lanes.get_mut(&lane) else {
            return;
        };
        let now = Millis::wall_clock_now().0;
        // Only a matching terminal result or explicit generation retirement changes pending receipts.
        prune(entries);
        for entry in entries.iter_mut().filter(|entry| {
            entry["terminal"] == false && entry["worker_generation"] == worker.get()
        }) {
            let (status, reason, terminal) = if let Some(update) = &update {
                if entry["request_id"] != update.request_id {
                    continue;
                }
                (
                    update.status.as_str(),
                    update.reason.as_str(),
                    update.terminal,
                )
            } else {
                ("unknown", "worker_disconnected", true)
            };
            let phase = match (status, terminal) {
                ("transport_accepted" | "mission_installed" | "unknown", true) => "unknown",
                ("cancelled", true) => "cancelled",
                ("rejected", true) => "rejected",
                ("transport_rejected" | "cast_failed_observed", true) => "failed",
                (
                    "cast_finished_observed"
                    | "craft_finished_observed"
                    | "processing_finished_observed"
                    | "vendor_delta_observed"
                    | "vendor_quote_observed"
                    | "enchant_finished_observed"
                    | "arrival_observed",
                    true,
                ) => "confirmed",
                (_, true) => "unknown",
                ("validated", false) => "validated",
                ("dispatched" | "cast_started_observed" | "spell_go_observed", false) => {
                    "dispatched"
                }
                _ => "preparing",
            };
            entry["phase"] = json!(phase);
            entry["status"] = json!(status);
            entry["reason"] = json!(reason);
            entry["terminal"] = json!(terminal);
            entry["updated_unix_ms"] = json!(now);
            entry["completion_evidence"] = if phase == "confirmed" {
                json!(reason)
            } else {
                Value::Null
            };
            if status == "vendor_quote_observed"
                && terminal
                && let Some(quote) = update
                    .as_ref()
                    .and_then(|update| update.vendor_quote.as_ref())
            {
                let cap = wow_control_proto::MAX_RECEIPT_VENDOR_OFFERS;
                entry["vendor"] = json!(quote.vendor);
                entry["offers"] = json!(quote.offers.iter().take(cap).collect::<Vec<_>>());
                entry["offers_truncated"] =
                    json!(quote.offers_truncated || quote.offers.len() > cap);
            }
            if matches!(phase, "dispatched" | "confirmed") || status == "transport_accepted" {
                entry["dispatch_outcome"] = json!(status);
            }
            if status == "transport_rejected" {
                entry["dispatch_outcome"] = json!("rejected");
            }
        }
        prune(entries);
    }
    pub fn query(&self, lane: LaneId, id: Option<u64>, limit: usize) -> Vec<Value> {
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entries) = state.lanes.get_mut(&lane) else {
            return vec![];
        };
        prune(entries);
        entries
            .iter()
            .rev()
            .filter(|entry| id.is_none_or(|id| entry["request_id"] == id))
            .take(limit.min(256))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::DebugGameplayAction;

    #[test]
    fn vendor_quote_receipt_confirms_and_preserves_bounded_price_rows() {
        use wow_domain::EntityId;
        let receipts = Receipts::default();
        let lane = LaneId(1);
        let worker = WorkerGeneration(2);
        let vendor = EntityId(836);
        let request = DebugGameplayRequest {
            request_id: 8,
            expected_run_id: "test".into(),
            expected_worker: worker,
            expires_unix_ms: Millis::wall_clock_now().0
                + DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
            action: DebugGameplayAction::VendorList { vendor },
        };
        receipts.queue(lane, &request).unwrap();
        receipts.update(
            lane,
            worker,
            DebugReceiptUpdate {
                request_id: 8,
                status: "vendor_quote_observed".into(),
                reason: "matching_current_vendor_list".into(),
                terminal: true,
                vendor_quote: Some(wow_control_proto::DebugVendorQuote {
                    vendor,
                    offers: serde_json::from_value(Value::Array(vec![
                        json!({"slot":10,"item":2127,"buy_count":1,"price_copper":57,"stock":null,"extended_cost":0});
                        65
                    ])).unwrap(),
                    offers_truncated: false,
                }),
            },
        );
        let results = receipts.query(lane, Some(8), 1);
        let quote = &results[0];
        assert_eq!(quote["phase"], "confirmed");
        assert_eq!(quote["completion_evidence"], "matching_current_vendor_list");
        assert_eq!(quote["vendor"], json!(vendor));
        assert_eq!(quote["offers"][0]["price_copper"], 57);
        assert_eq!(quote["offers"].as_array().unwrap().len(), 64);
        assert_eq!(quote["offers_truncated"], true);
    }

    #[test]
    fn local_control_receipts_do_not_claim_physical_stop_or_arrival() {
        let receipts = Receipts::default();
        let lane = LaneId(3);
        let worker = WorkerGeneration(2);
        for (request_id, action, status, reason) in [
            (
                50,
                DebugGameplayAction::Hold { seconds: 10 },
                "hold_armed",
                "local_scheduler_hold_armed",
            ),
            (
                51,
                DebugGameplayAction::ReplanRoute {},
                "replan_requested",
                "current_route_invalidated_destination_preserved",
            ),
            (
                52,
                DebugGameplayAction::Posture {
                    posture: wow_domain::DebugPosture::Sit,
                },
                "transport_accepted",
                "command_routed_no_gameplay_effect_confirmed",
            ),
        ] {
            receipts
                .queue(
                    lane,
                    &DebugGameplayRequest {
                        request_id,
                        expected_run_id: "test".into(),
                        expected_worker: worker,
                        expires_unix_ms: Millis::wall_clock_now().0
                            + DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
                        action,
                    },
                )
                .unwrap();
            let update = DebugReceiptUpdate {
                request_id,
                status: status.into(),
                reason: reason.into(),
                terminal: true,
                vendor_quote: None,
            };
            receipts.update(lane, WorkerGeneration(1), update.clone());
            assert_eq!(
                receipts.query(lane, Some(request_id), 1)[0]["phase"],
                "queued"
            );
            receipts.update(lane, worker, update);
            let result = &receipts.query(lane, Some(request_id), 1)[0];
            assert_eq!(result["status"], status);
            assert_eq!(result["reason"], reason);
            assert_eq!(result["phase"], "unknown");
            assert_eq!(result["terminal"], true);
            assert!(result["completion_evidence"].is_null());
        }
    }

    #[test]
    fn emote_transport_acceptance_is_not_animation_confirmation() {
        let receipts = Receipts::default();
        let lane = LaneId(3);
        let worker = WorkerGeneration(2);
        let request = DebugGameplayRequest {
            request_id: 63,
            expected_run_id: "test".into(),
            expected_worker: worker,
            expires_unix_ms: Millis::wall_clock_now().0
                + DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
            action: DebugGameplayAction::Emote {
                emote: wow_domain::DebugEmote::Cheer,
            },
        };
        receipts.queue(lane, &request).unwrap();
        assert_eq!(receipts.query(lane, Some(63), 1)[0]["action_type"], "emote");
        let update = DebugReceiptUpdate {
            request_id: 63,
            status: "transport_accepted".into(),
            reason: "command_routed_no_gameplay_effect_confirmed".into(),
            terminal: true,
            vendor_quote: None,
        };
        receipts.update(lane, WorkerGeneration(1), update.clone());
        assert_eq!(receipts.query(lane, Some(63), 1)[0]["phase"], "queued");
        receipts.update(lane, worker, update);
        let terminal = &receipts.query(lane, Some(63), 1)[0];
        assert_eq!(terminal["terminal"], true);
        assert_eq!(terminal["phase"], "unknown");
        assert_eq!(terminal["dispatch_outcome"], "transport_accepted");
        assert!(terminal["completion_evidence"].is_null());
    }

    #[test]
    fn retired_generation_does_not_create_a_queued_receipt() {
        let receipts = Receipts::default();
        let lane = LaneId(1);
        let request = DebugGameplayRequest {
            request_id: 11,
            expected_run_id: "test".into(),
            expected_worker: WorkerGeneration(2),
            expires_unix_ms: Millis::wall_clock_now().0
                + DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
            action: DebugGameplayAction::Hold { seconds: 10 },
        };
        receipts.lost(lane, request.expected_worker);
        assert_eq!(receipts.queue(lane, &request), Err("debug_session_changed"));
        assert!(receipts.query(lane, Some(11), 1).is_empty());
    }

    #[test]
    fn generation_bound_receipts_accept_matching_result_regardless_of_query_order() {
        use wow_domain::EntityId;
        for query_first in [false, true] {
            let receipts = Receipts::default();
            let lane = LaneId(1);
            let worker = WorkerGeneration(2);
            let vendor = EntityId(1);
            let request = DebugGameplayRequest {
                request_id: 12,
                expected_run_id: "test".into(),
                expected_worker: worker,
                expires_unix_ms: Millis::wall_clock_now().0
                    + DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
                action: DebugGameplayAction::VendorList { vendor },
            };
            receipts.queue(lane, &request).unwrap();
            receipts.update(
                lane,
                worker,
                DebugReceiptUpdate {
                    request_id: 12,
                    status: "dispatched".into(),
                    reason: "proxy_transport_accepted".into(),
                    terminal: false,
                    vendor_quote: None,
                },
            );
            if query_first {
                assert_eq!(receipts.query(lane, Some(12), 1)[0]["phase"], "dispatched");
            }
            let late = DebugReceiptUpdate {
                request_id: 12,
                status: "vendor_quote_observed".into(),
                reason: "matching_current_vendor_list".into(),
                terminal: true,
                vendor_quote: Some(wow_control_proto::DebugVendorQuote {
                    vendor,
                    offers: Vec::new(),
                    offers_truncated: false,
                }),
            };
            receipts.update(lane, worker, late.clone());
            let result = receipts.query(lane, Some(12), 1).remove(0);
            assert_eq!(result["phase"], "confirmed", "query_first={query_first}");
            assert_eq!(result["status"], "vendor_quote_observed");
            assert_eq!(result["reason"], "matching_current_vendor_list");
            assert_eq!(result["terminal"], true);
            assert_eq!(result["dispatch_outcome"], "vendor_quote_observed");
            assert_eq!(
                result["completion_evidence"],
                "matching_current_vendor_list"
            );
            assert_eq!(result["vendor"], json!(vendor));
            assert_eq!(result["offers"], json!([]));
            receipts.lost(lane, worker);
            receipts.update(lane, worker, late);
            assert_eq!(receipts.query(lane, Some(12), 1), vec![result]);
        }
    }

    #[test]
    fn deduplicates_and_ignores_an_earlier_worker_without_using_logs() {
        let receipts = Receipts::default();
        let lane = LaneId(1);
        let request = DebugGameplayRequest {
            request_id: 7,
            expected_run_id: "test".into(),
            expected_worker: WorkerGeneration(2),
            expires_unix_ms: Millis::wall_clock_now().0
                + DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
            action: DebugGameplayAction::CastSelf { spell: 31 },
        };
        receipts.queue(lane, &request).unwrap();
        assert_eq!(receipts.queue(lane, &request), Err("duplicate_request"));
        let update = DebugReceiptUpdate {
            request_id: 7,
            status: "cast_finished_observed".into(),
            reason: "matching_spell_go_observed".into(),
            terminal: true,
            vendor_quote: None,
        };
        receipts.update(lane, WorkerGeneration(1), update.clone());
        assert_eq!(receipts.query(lane, Some(7), 1)[0]["phase"], "queued");
        receipts.update(lane, WorkerGeneration(2), update);
        assert_eq!(receipts.query(lane, Some(7), 1)[0]["phase"], "confirmed");
        receipts.lost(lane, WorkerGeneration(2));
        assert_eq!(receipts.query(lane, Some(7), 1)[0]["phase"], "confirmed");
    }
}
