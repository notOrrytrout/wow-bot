use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};
use wow_control_proto::DebugReceiptUpdate;
use wow_domain::{DebugGameplayRequest, LaneId, WorkerGeneration, time::Millis};

#[derive(Default)]
pub struct Receipts(Mutex<HashMap<LaneId, VecDeque<Value>>>);

fn prune(entries: &mut VecDeque<Value>, now: u64) {
    for entry in entries.iter_mut() {
        if entry["terminal"] == false
            && entry["deadline_unix_ms"]
                .as_u64()
                .is_some_and(|deadline| now >= deadline)
        {
            entry["terminal"] = json!(true);
            entry["phase"] = json!("unknown");
            entry["reason"] = json!("receipt_deadline_elapsed");
            entry["updated_unix_ms"] = json!(now);
        }
    }
    entries.retain(|entry| {
        entry["terminal"] == false
            || entry["updated_unix_ms"]
                .as_u64()
                .is_some_and(|updated| now.saturating_sub(updated) <= 600_000)
    });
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
        let now = Millis::wall_clock_now().0;
        let mut lanes = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let entries = lanes.entry(lane).or_default();
        prune(entries, now);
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
            "queued_unix_ms":now, "updated_unix_ms":now,
            "deadline_unix_ms":request.expires_unix_ms.saturating_add(60_000)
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
        let mut lanes = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entries) = lanes.get_mut(&lane) else {
            return;
        };
        let now = Millis::wall_clock_now().0;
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
                ("timeout", true) => "expired",
                ("cancelled", true) => "cancelled",
                ("rejected", true) => "rejected",
                ("transport_rejected" | "cast_failed_observed", true) => "failed",
                (
                    "cast_finished_observed"
                    | "craft_finished_observed"
                    | "processing_finished_observed"
                    | "vendor_delta_observed"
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
            if matches!(phase, "dispatched" | "confirmed") || status == "transport_accepted" {
                entry["dispatch_outcome"] = json!(status);
            }
            if status == "transport_rejected" {
                entry["dispatch_outcome"] = json!("rejected");
            }
        }
        prune(entries, now);
    }
    pub fn query(&self, lane: LaneId, id: Option<u64>, limit: usize) -> Vec<Value> {
        let mut lanes = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entries) = lanes.get_mut(&lane) else {
            return vec![];
        };
        prune(entries, Millis::wall_clock_now().0);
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
    fn deduplicates_and_ignores_an_earlier_worker_without_using_logs() {
        let receipts = Receipts::default();
        let lane = LaneId(1);
        let request = DebugGameplayRequest {
            request_id: 7,
            expected_run_id: "test".into(),
            expected_worker: WorkerGeneration(2),
            expires_unix_ms: Millis::wall_clock_now().0 + 5000,
            action: DebugGameplayAction::CastSelf { spell: 31 },
        };
        receipts.queue(lane, &request).unwrap();
        assert_eq!(receipts.queue(lane, &request), Err("duplicate_request"));
        let update = DebugReceiptUpdate {
            request_id: 7,
            status: "cast_finished_observed".into(),
            reason: "matching_spell_go_observed".into(),
            terminal: true,
        };
        receipts.update(lane, WorkerGeneration(1), update.clone());
        assert_eq!(receipts.query(lane, Some(7), 1)[0]["phase"], "queued");
        receipts.update(lane, WorkerGeneration(2), update);
        assert_eq!(receipts.query(lane, Some(7), 1)[0]["phase"], "confirmed");
        receipts.lost(lane, WorkerGeneration(2));
        assert_eq!(receipts.query(lane, Some(7), 1)[0]["phase"], "confirmed");
    }
}
