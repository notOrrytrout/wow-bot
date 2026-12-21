// These records are observations of game state, not optimistic action receipts.
use serde_json::{Value, json};

const NAMES: &[&str] = &[
    "last_credit_increase",
    "last_became_complete",
    "last_reward",
    "last_giver_response",
    "last_acceptance",
    "last_same_giver_after_reward_acceptance",
];

pub(crate) fn quest_id(row: &Value) -> Option<u64> {
    row["quest"]
        .as_u64()
        .filter(|id| *id > 0 && u32::try_from(*id).is_ok())
}

fn matches(row: &Value, kind: &str) -> bool {
    if row["stream"] != "transitions" {
        return false;
    }
    let event = row["record_type"].as_str();
    if kind == "last_giver_response" {
        return matches!(
            event,
            Some(
                "quest_list_confirmed"
                    | "quest_direct_offer_confirmed"
                    | "quest_direct_dialog_confirmed"
            )
        );
    }
    if quest_id(row).is_none() {
        return false;
    }
    match kind {
        "last_credit_increase" => {
            event == Some("quest_progress_confirmed") && row["credit_increased"] == true
        }
        "last_became_complete" => {
            event == Some("quest_progress_confirmed") && row["became_complete"] == true
        }
        "last_reward" => event == Some("quest_reward_confirmed"),
        "last_acceptance" => event == Some("quest_acceptance_confirmed"),
        "last_same_giver_after_reward_acceptance" => {
            event == Some("quest_acceptance_confirmed") && row["same_giver_after_reward"] == true
        }
        _ => false,
    }
}

fn summarize(rows: &[Value], end_ms: Option<u64>, counts: bool, acceptance_covered: bool) -> Value {
    let fields: serde_json::Map<_, _> = NAMES
        .iter()
        .map(|&kind| {
            let mut matching = rows.iter().filter(|row| matches(row, kind));
            let mut count = 0_u64;
            let last = matching
                .by_ref()
                .filter_map(|row| {
                    let at = row["unix_ms"].as_u64()?;
                    count += 1;
                    Some((at, row))
                })
                .max_by_key(|(at, row)| (*at, row["sequence"].as_u64()));
            let latest = last.map(|(at, row)| {
                json!({
                    "quest":quest_id(row), "unix_ms":at,
                    "age_at_window_end_ms":end_ms.and_then(|end| end.checked_sub(at)),
                })
            });
            let value = if counts {
                let reported_count = (count > 0
                    || (acceptance_covered && kind == "last_acceptance"))
                    .then_some(count);
                json!({"evidence":if reported_count.is_some() {"recorded"} else {"not_observed"},
                "records":reported_count,"latest":latest})
            } else {
                json!(latest)
            };
            (kind.to_owned(), value)
        })
        .filter(|(kind, value)| {
            counts
                || !value.is_null()
                || !matches!(
                    kind.as_str(),
                    "last_acceptance" | "last_same_giver_after_reward_acceptance"
                )
        })
        .collect();
    Value::Object(fields)
}

pub(crate) fn read(rows: &[Value], end_ms: Option<u64>) -> Value {
    summarize(rows, end_ms, false, false)
}

pub(crate) fn progress(rows: &[Value], end_ms: Option<u64>, acceptance_covered: bool) -> Value {
    summarize(rows, end_ms, true, acceptance_covered)
}
