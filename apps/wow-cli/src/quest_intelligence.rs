//! Local retained observations only; no catalog inference or worker control.
use crate::diagnosis::milestones;
use serde_json::{Value, json};
use wow_infra::logging::wait_evidence::{is_wait_record, summarize_wait_evidence};

pub fn progress_record(row: &Value) -> bool {
    is_wait_record(row)
        || (row["stream"] == "transitions"
            && (milestones::is_quest_completion(row["record_type"].as_str())
                || matches!(
                    row["record_type"].as_str(),
                    Some(
                        "run_started"
                            | "quest_work_selected"
                            | "quest_acceptance_confirmed"
                            | "quest_progress_confirmed"
                            | "quest_list_confirmed"
                            | "quest_direct_offer_confirmed"
                            | "quest_direct_dialog_confirmed"
                            | "quest_list_timeout"
                            | "quest_turn_in_result"
                            | "progress_recovery"
                            | "progress_watchdog"
                            | "death_transition"
                            | "combat_survival_decision"
                    )
                )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_retains_both_completion_labels_without_receipt_inference() {
        for kind in ["quest_reward_confirmed", "quest_completion_confirmed"] {
            let row = json!({"stream":"transitions", "record_type":kind, "quest":10, "unix_ms":25});
            assert!(progress_record(&row));
            let report = progress(&[row], 1, None, None, json!({}), false);
            assert_eq!(report["window"]["last_retained_quest_event_ms"], 25);
            assert_eq!(
                report["milestones"]["last_reward"]["latest"]["reward_item_receipt"],
                "unverified"
            );
        }
    }
}

pub fn progress(
    rows: &[Value],
    lane: u64,
    run: Option<&str>,
    since: Option<u64>,
    quality: Value,
    unfiltered: bool,
) -> Value {
    let starts: Vec<_> = rows
        .iter()
        .filter(|row| row["record_type"] == "run_started")
        .collect();
    let acceptance_covered = unfiltered
        && since.is_none()
        && !starts.is_empty()
        && starts
            .iter()
            .all(|row| row["diagnostic_schema_version"] == 2)
        && starts.first().is_some_and(|row| row["sequence"] == 1)
        && [
            "malformed",
            "oversized",
            "sequence_gaps",
            "sequence_regressions",
            "file_resets",
            "partial_streams",
        ]
        .into_iter()
        .all(|key| quality[key].as_u64() == Some(0))
        && quality["window_truncated"] == false
        && quality["missing_streams"]
            .as_array()
            .is_some_and(|streams| !streams.iter().any(|stream| stream == "transitions"));
    let timestamps = || {
        rows.iter()
            .filter(|row| {
                milestones::is_quest_completion(row["record_type"].as_str())
                    || matches!(
                        row["record_type"].as_str(),
                        Some(
                            "quest_work_selected"
                                | "quest_acceptance_confirmed"
                                | "quest_progress_confirmed"
                                | "quest_list_confirmed"
                                | "quest_direct_offer_confirmed"
                                | "quest_direct_dialog_confirmed"
                                | "quest_list_timeout"
                                | "quest_turn_in_result"
                        )
                    )
            })
            .filter_map(|row| row["unix_ms"].as_u64())
    };
    let start = timestamps().min();
    let end = timestamps().max();
    let evidence = milestones::progress(rows, end, acceptance_covered);
    let last_meaningful = [
        "last_acceptance",
        "last_credit_increase",
        "last_became_complete",
        "last_reward",
    ]
    .into_iter()
    .filter_map(|key| {
        let item = &evidence[key]["latest"];
        Some((item["unix_ms"].as_u64()?, key, item))
    })
    .max_by_key(|(at, _, _)| *at)
    .map(|(_, key, item)| json!({"milestone":key,"evidence":item}));
    let samples = |kind: &str, field: &str| {
        let mut values: Vec<_> = rows
            .iter()
            .filter(|row| row["record_type"] == kind)
            .filter_map(|row| row[field].as_u64())
            .collect();
        if values.is_empty() {
            return Value::Null;
        }
        values.sort_unstable();
        let n = values.len();
        json!({"samples":n,"min_ms":values[0],"median_ms":values[n.div_ceil(2)-1],
            "p95_ms":values[(95*n).div_ceil(100)-1],"max_ms":values[n-1]})
    };
    let record_count = |kind: &str| {
        let count = rows.iter().filter(|row| row["record_type"] == kind).count();
        (count > 0).then_some(count)
    };
    let positive_count = |n: usize| (n > 0).then_some(n);
    let observed_dead_entries = rows
        .iter()
        .filter(|row| row["record_type"] == "death_transition" && row["state"] == "Dead")
        .count();
    let retreat_decisions = rows
        .iter()
        .filter(|row| row["record_type"] == "combat_survival_decision" && row["mode"] == "flee")
        .count();
    let watchdog_count = |signal: &str| {
        positive_count(
            rows.iter()
                .filter(|row| row["record_type"] == "progress_watchdog" && row[signal] == true)
                .count(),
        )
    };
    json!({
        "lane":lane,"run_id":run,"scope":"retained_quest_event_window",
        "evidence":if end.is_some() || acceptance_covered {"recorded"} else {"not_observed"},
        "window":{"requested_since_unix_ms":since,"first_retained_quest_event_ms":start,
            "last_retained_quest_event_ms":end,"retained_span_ms":end.zip(start).and_then(|(end,start)|end.checked_sub(start)),
            "end_basis":"last_retained_quest_event"},
        "milestones":evidence,
        "last_meaningful_progress":last_meaningful,
        "age_since_meaningful_progress_ms":last_meaningful.as_ref()
            .and_then(|last|last["evidence"]["age_at_window_end_ms"].as_u64()),
        "acceptance_zero_supported":acceptance_covered,
        "scheduler_wait_evidence":summarize_wait_evidence(rows),
        "counts":{"work_selections":record_count("quest_work_selected"),"giver_timeouts":record_count("quest_list_timeout"),
            "recoveries":record_count("progress_recovery")},
        "combat":{"observed_dead_entries":positive_count(observed_dead_entries),
            "retreat_decisions":positive_count(retreat_decisions),"confirmed_encounters":null,"companion_assists":null},
        "recovery":{"failure_streaks_reported":watchdog_count("repeated_failure"),
            "streaks_resolved_by_evidence":watchdog_count("meaningful_progress"),
            "unresolved":null},
        "durations":{"list_response_wait":samples("quest_list_confirmed", "wait_ms"),
            "direct_offer_response_wait":samples("quest_direct_offer_confirmed", "wait_ms"),
            "direct_dialog_response_wait":samples("quest_direct_dialog_confirmed", "wait_ms"),
            "turn_in_step_wait":samples("quest_turn_in_result", "wait_ms"),
            "quest_acceptance_to_reward":null,"travel":null,"combat":null,"idle":null},
        "quality":quality,
    })
}

pub fn candidates(rows: &[Value], lane: u64, run: Option<&str>, quality: Value) -> Value {
    let data = rows.iter().rev().find_map(|row| {
        let quest = milestones::quest_id(row)?;
        let observed = row["alternatives"].as_array().map(|alternatives| alternatives.iter()
            .take(8).filter_map(|candidate| {
                let id = milestones::quest_id(candidate)?;
                Some(json!({
                    "quest":id,"kind":candidate["kind"].as_str(),"reason":candidate["reason"].as_str(),
                    "ready":candidate["ready"].as_bool(),"npc_verified":candidate["npc_verified"].as_bool(),
                    "straight_line_yards":candidate["straight_line_yards"].as_f64()
                }))
            }).collect::<Vec<_>>());
        Some(json!({
            "unix_ms":row["unix_ms"].as_u64(),
            "selected":{"quest":quest, "kind":row["kind"].as_str(),"reason":row["reason"].as_str(),
                "estimated_walk_yards":row["estimated_walk_yards"].as_f64()},
            "alternatives":observed,
        }))
    });
    json!({"lane":lane,"run_id":run,"scope":"latest_retained_selection",
        "evidence":if data.is_some() {"recorded"} else {"not_observed"},
        "data":data,"quality":quality})
}

pub fn capability(op: &str, quest: Option<u32>) -> Value {
    if op == "capabilities" {
        return json!({
            "scope":"local_worker_diagnostics",
            "supported":{"progress_report":"retained_milestones","candidates":"retained_selection_only",
                "blockers":"published_snapshot","available":"observed_offers"},
            "not_supported":["catalog-wide quest chain graph","catalog-wide quest prerequisite evaluation"],
        });
    }
    json!({"quest":quest,"scope":"quest_catalog","evidence":"unavailable","data":null,
        "reason":"verified_prerequisite_and_chain_edges_not_available"})
}

#[cfg(test)]
mod wait_evidence_tests {
    use super::*;
    #[test]
    fn progress_report_includes_only_retained_wait_evidence_without_inferred_idle_time() {
        let row = json!({"stream":"transitions","record_type":"scheduler_waiting","category":"other","unix_ms":1000});
        assert!(progress_record(&row));
        let report = progress(&[row], 1, Some("synthetic"), None, json!({}), false);
        assert_eq!(
            report["scheduler_wait_evidence"],
            json!({"observed_records":1,"specific_category_records":0,"unspecified_category_records":1})
        );
        assert!(report["window"]["last_retained_quest_event_ms"].is_null());
        assert!(report["durations"]["idle"].is_null());
    }
}
