use serde_json::{Value, json};
use std::collections::BTreeMap;
use wow_state::diagnostic_performance::{ProjectionHistogram, ProjectionPerformance};

fn projection_timing(h: &ProjectionHistogram) -> Value {
    json!({"count":h.count, "min_us":h.min_us, "median_upper_us":h.upper_quantile_us(50),
         "p95_upper_us":h.upper_quantile_us(95), "p99_upper_us":h.upper_quantile_us(99),
         "max_us":h.max_us, "total_us":h.total_us})
}

fn intervals(values: &mut [u64]) -> Value {
    values.sort_unstable();
    let percentile = |p: usize| {
        values.get(
            values
                .len()
                .saturating_mul(p)
                .div_ceil(100)
                .saturating_sub(1),
        )
    };
    json!({"count":values.len(),"min_ms":values.first(),"median_ms":percentile(50),"p95_ms":percentile(95),
           "p99_ms":percentile(99),"max_ms":values.last()})
}

pub(crate) fn read(rows: &[Value], topic: &str) -> Value {
    let mut counts = BTreeMap::new();
    let mut facing = Vec::new();
    let mut confirmation = Vec::new();
    let mut steps = Vec::new();
    let mut planning = Vec::new();
    let mut route_ends = BTreeMap::<String, u64>::new();
    let mut cancellations = BTreeMap::<String, u64>::new();
    let mut last_steps = BTreeMap::new();
    let mut projection = None;
    let scope = |row: &Value| {
        (
            row["run_id"].as_str().map(str::to_owned),
            row["lane"].as_u64(),
        )
    };
    let canonical: std::collections::HashSet<_> = rows
        .iter()
        .filter(|row| {
            row["record_type"] == "facing_terminal"
                || (row["record_type"] == "facing_request" && row["facing_action_id"].is_u64())
        })
        .map(scope)
        .collect();
    for row in rows {
        let event = row["record_type"].as_str().unwrap_or_default();
        let metric = match event {
            "quest_work_selected" => "quest_work_selections",
            "quest_interaction_dispatched" => "quest_interactions_dispatched",
            "facing_request" => "facing_requests",
            "quest_transport_rejected" => "quest_transport_rejections",
            "quest_list_timeout" => "quest_list_timeouts",
            "quest_list_confirmed" => {
                confirmation.extend(row["wait_ms"].as_u64());
                "quest_list_confirmations"
            }
            "quest_direct_offer_confirmed" | "quest_direct_dialog_confirmed" => {
                confirmation.extend(row["wait_ms"].as_u64());
                "quest_direct_responses"
            }
            "facing_terminal" => {
                facing.extend(row["elapsed_ms"].as_u64());
                match row["outcome"].as_str() {
                    Some("observed") => "facing_confirmations",
                    Some("written_fallback") => "facing_written_fallbacks",
                    Some("timeout_fallback") => "facing_timeouts",
                    Some("cancelled") => "facing_cancellations",
                    _ => continue,
                }
            }
            "quest_facing_resumed" => {
                *counts.entry("facing_preparations_resumed").or_insert(0u64) += 1;
                if canonical.contains(&scope(row)) {
                    continue;
                }
                facing.extend(row["elapsed_ms"].as_u64());
                match row["confirmed"].as_bool() {
                    Some(true) => "facing_confirmations",
                    Some(false) => "facing_timeouts",
                    None => continue,
                }
            }
            "loot_close_timeout" => "loot_close_timeouts",
            "world_projection_performance" => {
                if let Ok(report) = serde_json::from_value::<ProjectionPerformance>(row.clone()) {
                    projection = Some(report);
                }
                continue;
            }
            "movement_route_installed" => {
                planning.extend(row["planning_ms"].as_u64());
                continue;
            }
            "movement_route_discarded_stale" | "movement_route_rejected" => {
                let reason = row["reason"].as_str().unwrap_or("unavailable").to_owned();
                *cancellations.entry(reason).or_default() += 1;
                continue;
            }
            "movement_progress" | "movement_route_arrived" => {
                if let Some(state) = row["status"].as_str() {
                    *route_ends.entry(state.to_owned()).or_default() += 1;
                }
                continue;
            }
            "movement_step_selected" => {
                if let (Some(id), Some(time)) =
                    (row["movement_id"].as_u64(), row["unix_ms"].as_u64())
                {
                    let key = (row["run_id"].as_str(), row["lane"].as_u64(), id);
                    if let Some(previous) = last_steps.insert(key, time)
                        && let Some(interval) = time.checked_sub(previous)
                    {
                        steps.push(interval);
                    }
                }
                continue;
            }
            _ => continue,
        };
        *counts.entry(metric).or_insert(0u64) += 1;
    }
    let actions = json!({"counts":counts,"facing_wait_ms":intervals(&mut facing),
        "action_confirmation_ms":intervals(&mut confirmation),"scope":"retained_event_window"});
    let world = projection.map(|p| json!({
        "frames_received":p.frames_received,"frames_without_observation_changes":p.frames_without_observation_changes,
        "world_projection_count":p.world_projection_count,"world_projection_objects":p.world_projection_objects,
        "projection_skipped_count":p.projection_skipped_count,"motion_refresh_count":p.motion_refresh_count,
        "motion_refresh_age_ms":p.motion_refresh_age_ms,"world_projection_us":projection_timing(&p.world_projection_us),
        "inventory_projection_us":projection_timing(&p.inventory_projection_us),
        "recent_projection_us":projection_timing(&p.recent_projection_us),"scope":"most_recent_adapter_session"
    }));
    let movement = json!({"within_route_step_interval_ms":intervals(&mut steps),
        "route_planning_ms":intervals(&mut planning),"recorded_route_cancellations_or_rejections":cancellations,
        "reported_progress_statuses":route_ends,"scope":"retained_event_window"});
    let capture = json!({"scope":"capture_process","note":"Use debug capture output for polling and I/O counters; the offline capture benchmark reports CPU."});
    match topic {
        "actions" => actions,
        "world" => json!(world),
        "movement" => movement,
        "capture" => capture,
        _ => json!({"actions":actions,"world":world,"movement":movement,"capture":capture}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn facing_terminals_count_once_and_keep_historical_resume_fallback() {
        let rows = [
            json!({"run_id":"new","lane":2,"record_type":"facing_request","facing_action_id":12}),
            json!({"run_id":"new","lane":2,"record_type":"facing_terminal","outcome":"observed","elapsed_ms":37}),
            json!({"run_id":"new","lane":2,"record_type":"quest_facing_resumed","confirmed":true,"elapsed_ms":40}),
            json!({"run_id":"old","lane":2,"record_type":"quest_facing_resumed","confirmed":false,"elapsed_ms":1000}),
            json!({"run_id":"new","lane":2,"record_type":"facing_terminal","outcome":"cancelled","elapsed_ms":6}),
            json!({"run_id":"new","lane":2,"record_type":"facing_terminal","outcome":"written_fallback","elapsed_ms":150,"authoritatively_confirmed":false,"local_write_received":true}),
        ];
        let result = read(&rows, "actions");
        assert_eq!(result["counts"]["facing_confirmations"], 1);
        assert_eq!(result["counts"]["facing_timeouts"], 1);
        assert_eq!(result["counts"]["facing_cancellations"], 1);
        assert_eq!(result["counts"]["facing_written_fallbacks"], 1);
        assert_eq!(result["counts"]["facing_preparations_resumed"], 2);
        assert_eq!(result["facing_wait_ms"]["count"], 4);
    }

    #[test]
    fn movement_intervals_do_not_cross_routes_and_missing_projection_is_unknown() {
        let event = |route, time| json!({"record_type":"movement_step_selected","run_id":"r","lane":2,"movement_id":route,"unix_ms":time});
        let rows = [event(1, 100), event(1, 200), event(2, 950), event(2, 1052)];
        let result = read(&rows, "summary");
        assert!(result["world"].is_null());
        assert_eq!(
            result["movement"]["within_route_step_interval_ms"]["count"],
            2
        );
        assert_eq!(
            result["movement"]["within_route_step_interval_ms"]["p95_ms"],
            102
        );
    }
}
