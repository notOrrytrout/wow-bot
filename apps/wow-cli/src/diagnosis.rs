// Read-only summaries of the same bounded windows as the detailed CLI views.
mod milestones;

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
    let nav_available = rows.iter().any(|row| row["stream"] == "navigation");
    let transitions_available = rows.iter().any(|row| row["stream"] == "transitions");
    let start = rows.first().and_then(|row| row["unix_ms"].as_u64());
    let end = rows.last().and_then(|row| row["unix_ms"].as_u64());
    let span = start
        .zip(end)
        .and_then(|(a, b)| b.checked_sub(a))
        .filter(|span| *span > 0);
    let mut git = BTreeSet::new();
    let mut schemas = BTreeSet::new();
    let mut startup_records = 0u64;
    let mut incomplete_identity = 0u64;
    let mut general_transport = BTreeMap::<(u64, u64), Option<bool>>::new();
    let mut unscoped_transport = 0u64;
    let mut sent_with_instance = BTreeSet::new();
    let mut transport_with_instance = BTreeMap::new();
    let mut debug_receipts = BTreeMap::<(u64, u64), Option<&str>>::new();
    let mut unscoped_debug_receipts = 0u64;
    let mut grouped_failures = BTreeMap::new();
    let mut action_outcomes = BTreeMap::<&str, u64>::new();
    let mut action_ids = BTreeSet::new();
    let mut accepted_facing_transport = 0u64;
    let mut rejected_facing_transport = 0u64;
    let mut installed = BTreeMap::new();
    let mut first_dispatch = BTreeMap::new();
    let mut selected_quests = BTreeMap::new();
    let mut turn_in_delays = Vec::new();
    let mut orientations = BTreeMap::new();
    let mut failures = BTreeMap::new();
    let mut movements = BTreeSet::new();
    let mut pending = BTreeSet::new();
    let mut facing_observed = false;
    let mut selected = None;
    let mut rejected = 0;
    let mut steps = 0;
    let mut decisions = 0;
    let mut transports = 0;
    let mut deadlines = Vec::new();
    for row in &rows {
        let id = row["facing_action_id"].as_u64();
        let epoch = row["_summary_worker_epoch"].as_u64();
        let worker = row["_summary_worker_instance"][0]
            .as_u64()
            .zip(row["_summary_worker_instance"][1].as_u64());
        let time = row["unix_ms"].as_u64();
        let mission = row["mission_id"].as_u64();
        let quest = row["quest"].as_u64();
        if row["record_type"] == "run_started"
            && matches!(
                row["stream"].as_str(),
                Some("navigation" | "transitions" | "movement-heartbeats" | "network")
            )
        {
            startup_records += 1;
            let revision = row["git_revision"].as_str().filter(|value| {
                matches!(value.len(), 40 | 64) && value.bytes().all(|b| b.is_ascii_hexdigit())
            });
            let schema = row["diagnostic_schema_version"].as_u64();
            if revision.is_none() || schema.is_none() {
                incomplete_identity += 1;
            }
            git.extend(revision.map(str::to_ascii_lowercase));
            schemas.extend(schema);
        }

        match (row["stream"].as_str(), row["record_type"].as_str()) {
            (Some("network"), Some("action_transport_result")) => {
                match (epoch, row["action_id"].as_u64(), row["accepted"].as_bool()) {
                    (Some(epoch), Some(action), Some(accepted)) if action > 0 => {
                        record_once(&mut general_transport, (epoch, action), accepted);
                        if let Some(worker) = worker {
                            record_once(&mut transport_with_instance, (worker, action), accepted);
                        }
                    }
                    _ => unscoped_transport += 1,
                }
            }
            (Some("transitions"), Some("debug_action_status")) if row["terminal"] == true => {
                match (epoch, row["request_id"].as_u64(), row["status"].as_str()) {
                    (Some(epoch), Some(request), Some(status)) if request > 0 => {
                        let status = match status {
                            "transport_accepted"
                            | "transport_rejected"
                            | "cancelled"
                            | "timeout"
                            | "rejected"
                            | "world_confirmed"
                            | "mission_installed"
                            | "vendor_quote_observed"
                            | "vendor_delta_observed"
                            | "vendor_unconfirmed"
                            | "processing_finished_observed"
                            | "processing_unconfirmed"
                            | "craft_finished_observed"
                            | "craft_unconfirmed"
                            | "enchant_finished_observed"
                            | "cast_finished_observed"
                            | "cast_failed_observed"
                            | "arrival_observed" => status,
                            _ => "other",
                        };
                        record_once(&mut debug_receipts, (epoch, request), status);
                    }
                    _ => unscoped_debug_receipts += 1,
                }
            }
            (Some("transitions"), Some("quest_work_selected")) => {
                selected = row["quest"].as_u64();
                decisions += 1;
                if row["kind"] == "turn_in"
                    && let Some((quest, time)) = quest.zip(time)
                {
                    selected_quests.entry((epoch, quest)).or_insert(time);
                }
            }
            (Some("transitions"), Some("mission_installed")) => {
                selected_quests.retain(|(scope, _), _| *scope != epoch);
                if let Some((mission, time)) = mission.zip(time) {
                    installed.insert((epoch, mission), time);
                }
            }
            (Some("transitions"), Some("action_decision")) => {
                if let Some(result) = row["result"].as_str() {
                    let outcome = match result {
                        "Sent" | "Rejected" | "TransportClosed" | "DeferredMovement"
                        | "DeferredSpatial" | "DeferredDismount" => result,
                        _ => "other",
                    };
                    *action_outcomes.entry(outcome).or_default() += 1;
                    if let Some(action) = row["action_id"].as_u64() {
                        action_ids.insert((epoch, action));
                    }
                    if result == "Sent"
                        && let Some((worker, action)) = worker.zip(row["action_id"].as_u64())
                        && action > 0
                    {
                        sent_with_instance.insert((worker, action));
                    }
                    if result == "Sent"
                        && let Some((mission, time)) = mission.zip(time)
                    {
                        if let Some(delay) = installed
                            .get(&(epoch, mission))
                            .and_then(|at| time.checked_sub(*at))
                        {
                            first_dispatch
                                .entry((epoch, mission, installed[&(epoch, mission)]))
                                .or_insert(delay);
                        }
                    }
                }
            }
            (Some("transitions"), Some("quest_turn_in_result")) => {
                if let Some((quest, time)) = quest.zip(time)
                    && let Some(delay) = selected_quests
                        .remove(&(epoch, quest))
                        .and_then(|at| time.checked_sub(at))
                    && row["confirmed"] == true
                {
                    turn_in_delays.push(delay);
                }
            }
            (Some("transitions"), Some("facing_request")) => {
                facing_observed = true;
                if let Some(id) = id {
                    pending.insert((epoch, id));
                }
            }
            (Some("transitions"), Some("facing_terminal")) => {
                facing_observed = true;
                if let Some(id) = id {
                    pending.remove(&(epoch, id));
                }
                if let Some(reason) = row["orientation_evidence"].as_str() {
                    *orientations.entry(reason).or_insert(0u64) += 1;
                }
            }
            (Some("transitions"), Some("facing_action_transport")) => {
                transports += 1;
                match row["transport_accepted"].as_bool() {
                    Some(true) => accepted_facing_transport += 1,
                    Some(false) => rejected_facing_transport += 1,
                    None => {}
                }
            }
            (Some("transitions"), Some("scheduler_deadline_observed")) => {
                deadlines.push(row.clone())
            }
            (Some("navigation"), Some("movement_step_selected")) => steps += 1,
            (
                Some("navigation"),
                Some(
                    kind @ ("movement_step_rejected"
                    | "movement_route_rejected"
                    | "movement_route_deadline_exceeded"
                    | "movement_route_discarded_stale"),
                ),
            ) => {
                let reason = events::navigation_reason_code(row["reason"].as_str().unwrap_or(""));
                if kind == "movement_step_rejected" {
                    rejected += 1;
                    if let Some(movement) = row["movement_id"].as_u64() {
                        movements.insert((epoch, movement));
                    }
                    *failures.entry(reason.unwrap_or("unknown")).or_insert(0u64) += 1;
                }
                let work = row["work_id"].as_u64();
                let movement = if work.is_none() {
                    row["movement_id"].as_u64()
                } else {
                    None
                };
                if work.is_some() || movement.is_some() {
                    let group = (
                        epoch,
                        movement_purpose(row["purpose"].as_str()),
                        work,
                        movement,
                        kind,
                        reason,
                    );
                    *grouped_failures.entry(group).or_insert(0u64) += 1;
                }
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
    let rate = |count: u64, available| {
        if available {
            span.map(|span| count as f64 * 60_000.0 / span as f64)
        } else {
            None
        }
    };
    let attempted_steps = steps + rejected;
    let percentage =
        |n: u64, denominator: u64| (denominator > 0).then(|| n as f64 * 100.0 / denominator as f64);
    let action_records: u64 = action_outcomes.values().sum();
    let action_sent = action_outcomes.get("Sent").copied().unwrap_or(0);
    let action_rejected = action_outcomes.get("Rejected").copied().unwrap_or(0);
    let facing_known = accepted_facing_transport + rejected_facing_transport;
    let mut first_dispatch: Vec<_> = first_dispatch.into_values().collect();
    let repeated: Vec<_> = grouped_failures
        .into_iter()
        .filter(|(_, count)| *count > 1)
        .map(|((scope, purpose, work_id, movement_id, classification, reason), count)| {
            json!({
                "worker_window_epoch":scope,"purpose":purpose,"work_id":work_id,"movement_id":movement_id,"classification":classification,
                "reason_code":reason,"count":count,
            })
        })
        .collect();
    let count = |field: &str| actions["counts"][field].as_u64().unwrap_or(0);
    let facing_terminal_samples =
        count("facing_confirmations") + count("facing_timeouts") + count("facing_cancellations");
    let mut general_accepted = 0u64;
    let mut general_rejected = 0u64;
    let mut general_conflicting = 0u64;
    for value in general_transport.into_values() {
        match value {
            Some(true) => general_accepted += 1,
            Some(false) => general_rejected += 1,
            None => general_conflicting += 1,
        }
    }
    let general_samples = general_accepted + general_rejected;
    let (mut matched_accept, mut matched_reject, mut matched_conflict) = (0, 0, 0);
    for key in &sent_with_instance {
        match transport_with_instance.get(key) {
            Some(Some(true)) => matched_accept += 1,
            Some(Some(false)) => matched_reject += 1,
            Some(None) => matched_conflict += 1,
            None => {}
        }
    }
    let mut debug_terminal_outcomes = BTreeMap::new();
    let mut debug_conflicting = 0u64;
    for value in debug_receipts.into_values() {
        if let Some(status) = value {
            *debug_terminal_outcomes.entry(status).or_insert(0u64) += 1;
        } else {
            debug_conflicting += 1;
        }
    }
    let identity = if git.len() > 1 || schemas.len() > 1 {
        "mixed"
    } else if git.is_empty() && schemas.is_empty() {
        "not_observed"
    } else if incomplete_identity > 0 {
        "partial"
    } else {
        "recorded"
    };
    Ok(json!({
        "format_version":1,"scope":"retained_event_window","lane":lane,"run_id":run,
        "start_ms":start,"end_ms":end,"observed_span_ms":span,
        "rate_scope":"Per minute of the retained event span across streams, not whole-run uptime.",
        "zero_scope":"Zero means no matching records in an observed stream; it does not prove no activity occurred.",
        "identity":{"evidence":identity,"git_revision":(identity=="recorded").then(|| git.iter().next().map(String::as_str)).flatten(),
            "git_revisions":git,"diagnostic_schema_versions":schemas,
            "startup_records":startup_records,"startup_records_missing_identity":incomplete_identity,
            "envelope_schema_version":1},
        "quality":quality,"findings":findings,
        "quest":{"last_selected":selected,"decisions":transitions_available.then_some(decisions),
        "decisions_per_minute":rate(decisions, transitions_available),"completed_pending_turn_in":ready,"snapshot_ms":snap["unix_ms"]},
        "mission_progress":{"latest_milestones":milestones::read(&rows, end),
            "installation_to_first_sent_action_ms":intervals(&mut first_dispatch),
            "turn_in_selection_to_confirmed_response_ms":intervals(&mut turn_in_delays),
            "note":"Dispatch and turn-in response timings do not imply reward or time spent moving."},
        "action_lifecycle":{"decision_records":transitions_available.then_some(action_records),
            "distinct_action_ids":(!action_ids.is_empty()).then_some(action_ids.len()),
            "by_dispatch_outcome":transitions_available.then_some(action_outcomes),
            "sent_per_minute":rate(action_sent,transitions_available),
            "sent_percent":percentage(action_sent,action_records),
            "rejected_percent":percentage(action_rejected,action_records),
            "facing_transport_accepted_percent":percentage(accepted_facing_transport,facing_known),
            "facing_transport_sample_count":(facing_known>0).then_some(facing_known),
            "general_transport":{
                "sample_count":(general_samples>0).then_some(general_samples),
                "accepted_percent":percentage(general_accepted,general_samples),
                "conflicting_action_keys":general_conflicting,"unscoped_records":unscoped_transport,
                "scope":"Network action results deduplicated within each retained worker startup boundary; not correlated to another stream."
            },
            "sent_transport_correlation":(!sent_with_instance.is_empty()).then(|| json!({
                "scoped_sent_actions":sent_with_instance.len(),"matching_acceptances":matched_accept,
                "matching_rejections":matched_reject,"conflicting_matches":matched_conflict,
                "no_retained_receipt":sent_with_instance.len()-matched_accept-matched_reject-matched_conflict,
            })),
            "debug_receipts":{"terminal_status_counts":(!debug_terminal_outcomes.is_empty()).then_some(debug_terminal_outcomes),
                "unscoped_records":unscoped_debug_receipts,"conflicting_request_keys":debug_conflicting},
            "note":"Sent is worker dispatch, not acceptance or effect; acceptance is not an observed gameplay effect."},
        "actions":actions,
        "facing":{"unmatched_requests":facing_observed.then_some(pending.len()),"orientation_evidence":(!orientations.is_empty()).then_some(orientations),
        "transport_records":(transports>0).then_some(transports),
        "terminal_sample_count":(facing_terminal_samples>0).then_some(facing_terminal_samples),
        "timeout_percent":percentage(count("facing_timeouts"),facing_terminal_samples)},
        "scheduler":{"latency":(!deadlines.is_empty()).then_some(&latency["data"])},
        "navigation":{"selected_steps":nav_available.then_some(steps),"rejected_steps":nav_available.then_some(rejected),
            "rejected_movement_ids":nav_available.then_some(movements.len()),"by_reason":nav_available.then_some(failures),
            "rejected_per_minute":rate(rejected,nav_available),
            "rejected_percent_of_selected_or_rejected":percentage(rejected,attempted_steps),
            "repeated_failure_groups":nav_available.then_some(repeated)}
    }))
}

fn record_once<K: Ord, T: Copy + PartialEq>(
    records: &mut BTreeMap<K, Option<T>>,
    key: K,
    value: T,
) {
    records
        .entry(key)
        .and_modify(|prior| {
            if *prior != Some(value) {
                *prior = None;
            }
        })
        .or_insert(Some(value));
}

fn movement_purpose(value: Option<&str>) -> Option<&'static str> {
    const PURPOSES: &[&str] = &[
        "Quest",
        "SearchArea",
        "BattlegroundEscort",
        "LocalExploration",
        "FrostmaneExploration",
        "ApproachGroundedTarget",
        "SurvivalApproach",
        "TacticalReposition",
        "Escape",
        "CorpseRun",
        "RepairVendor",
        "ClassTrainer",
        "ProfessionTrainer",
        "Banker",
    ];
    let value = value?;
    if value.starts_with("BattlegroundEscort(") {
        return Some("BattlegroundEscort");
    }
    PURPOSES.iter().copied().find(|purpose| *purpose == value)
}

fn intervals(values: &mut [u64]) -> Value {
    values.sort_unstable();
    let n = values.len();
    if n == 0 {
        return Value::Null;
    }
    json!({"count":n,"median_ms":values[n.div_ceil(2)-1],
        "p95_ms":values[(95*n).div_ceil(100)-1],"max_ms":values[n-1]})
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
    let normalized: BTreeMap<_, _> = [
        "/navigation/rejected_per_minute",
        "/navigation/rejected_percent_of_selected_or_rejected",
        "/action_lifecycle/sent_per_minute",
        "/action_lifecycle/sent_percent",
        "/action_lifecycle/rejected_percent",
        "/action_lifecycle/facing_transport_accepted_percent",
        "/action_lifecycle/general_transport/accepted_percent",
        "/facing/timeout_percent",
        "/quest/decisions_per_minute",
        "/mission_progress/installation_to_first_sent_action_ms/p95_ms",
        "/mission_progress/turn_in_selection_to_confirmed_response_ms/p95_ms",
    ]
    .into_iter()
    .map(|path| {
        let number = |value: &Value| value.pointer(path)?.as_f64();
        (
            path,
            number(&after).zip(number(&before)).map(|(a, b)| a - b),
        )
    })
    .collect();
    json!({"format_version":1,"lane":after["lane"],"before":before,"after":after,
        "after_minus_before":changes,"normalized_after_minus_before":normalized})
}
