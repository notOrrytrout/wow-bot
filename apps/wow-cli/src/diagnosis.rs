// Read-only summaries of the same bounded windows as the detailed CLI views.
use super::{AppPaths, events, performance, snapshot_for_run};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub fn report(paths: &AppPaths, lane: u64, run: Option<&str>) -> Result<Value> {
    let mut history = events::History::default();
    let mut rows = history.read_summary(&paths.logs, lane, run)?;
    let run = run
        .or_else(|| rows.last()?["run_id"].as_str())
        .context("run_unavailable")?
        .to_owned();
    rows.retain(|r| r["run_id"] == run);
    anyhow::ensure!(!rows.is_empty(), "run_unavailable");
    let snap = snapshot_for_run(paths, lane, Some(&run), true);
    let ready = snap["quest"]["active"].as_array().map(|quests| {
        quests
            .iter()
            .filter(|q| q["complete"] == true)
            .filter_map(|q| q["quest"].as_u64())
            .collect::<Vec<_>>()
    });
    let mut orientations = BTreeMap::new();
    let mut failures = BTreeMap::new();
    let mut movements = BTreeSet::new();
    let mut pending = BTreeSet::new();
    let mut selected = None;
    let mut rejected = 0;
    let mut steps = 0;
    let mut decisions = 0;
    let mut transports = 0;
    let mut deadlines = Vec::new();
    for row in &rows {
        let id = row["facing_action_id"].as_u64();
        match (row["stream"].as_str(), row["record_type"].as_str()) {
            (Some("transitions"), Some("quest_work_selected")) => {
                selected = row["quest"].as_u64();
                decisions += 1;
            }
            (Some("transitions"), Some("facing_request")) => pending.extend(id),
            (Some("transitions"), Some("facing_terminal")) => {
                if let Some(id) = id {
                    pending.remove(&id);
                }
                if let Some(reason) = row["orientation_evidence"].as_str() {
                    *orientations.entry(reason).or_insert(0u64) += 1;
                }
            }
            (Some("transitions"), Some("facing_action_transport")) => transports += 1,
            (Some("transitions"), Some("scheduler_deadline_observed")) => {
                deadlines.push(row.clone())
            }
            (Some("navigation"), Some("movement_step_selected")) => steps += 1,
            (Some("navigation"), Some("movement_step_rejected")) => {
                rejected += 1;
                movements.extend(row["movement_id"].as_u64());
                *failures
                    .entry(row["reason"].as_str().unwrap_or("unknown"))
                    .or_insert(0u64) += 1;
            }
            _ => {}
        }
    }
    let actions = performance::read(&rows, "actions");
    let quality = history.quality();
    let latency = events::operational_evidence(
        &deadlines,
        "scheduler",
        "latency",
        None,
        lane,
        Some(&run),
        Value::Null,
    );
    let mut findings = Vec::new();
    if actions["counts"]["facing_timeouts"].as_u64().unwrap_or(0) > 0 {
        findings.push("facing_timeout");
    }
    if rejected > 0 {
        findings.push("movement_step_rejected");
    }
    if quality["window_truncated"] == true
        || [
            "sequence_gaps",
            "malformed",
            "oversized",
            "partial_streams",
            "sequence_regressions",
        ]
        .iter()
        .any(|k| quality[k].as_u64().unwrap_or(0) > 0)
    {
        findings.push("incomplete_history");
    }
    Ok(json!({
        "format_version":1,"scope":"retained_event_window","lane":lane,"run_id":run,
        "start_ms":rows.first().unwrap()["unix_ms"],"end_ms":rows.last().unwrap()["unix_ms"],
        "quality":quality,"findings":findings,
        "quest":{"last_selected":selected,"decisions":decisions,"completed_pending_turn_in":ready,"snapshot_ms":snap["unix_ms"]},
        "actions":actions,
        "facing":{"unmatched_requests":pending.len(),"orientation_evidence":(!orientations.is_empty()).then_some(orientations),
        "transport_records":(transports>0).then_some(transports)},
        "scheduler":{"latency":(!deadlines.is_empty()).then_some(&latency["data"])},
        "navigation":{"selected_steps":steps,"rejected_steps":rejected,"rejected_movement_ids":movements.len(),"by_reason":failures}
    }))
}

pub fn compare(before: Value, after: Value) -> Value {
    let mut changes = BTreeMap::new();
    for key in [
        "/navigation/selected_steps",
        "/navigation/rejected_steps",
        "/actions/counts/facing_requests",
        "/actions/counts/facing_timeouts",
        "/actions/facing_wait_ms/p95_ms",
        "/scheduler/latency/facing/p95_ms",
        "/quest/decisions",
    ] {
        let number = |v: &Value| v.pointer(key)?.as_i64();
        changes.insert(
            key,
            number(&after)
                .zip(number(&before))
                .map(|(a, b)| a.saturating_sub(b)),
        );
    }
    json!({"format_version":1,"lane":after["lane"],"before":before,"after":after,"after_minus_before":changes})
}
