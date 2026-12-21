// These records are observations of game state, not optimistic action receipts.
use serde_json::{Value, json};

pub(super) fn read(rows: &[Value], end_ms: Option<u64>) -> Value {
    let mut credit = None;
    let mut objectives_complete = None;
    let mut reward = None;
    let mut interaction_response = None;
    for row in rows.iter().filter(|row| row["stream"] == "transitions") {
        let Some(at) = row["unix_ms"].as_u64() else {
            continue;
        };
        let quest = row["quest"].as_u64();
        match row["record_type"].as_str() {
            Some("quest_progress_confirmed") if quest.is_some() => {
                if row["credit_increased"] == true {
                    credit = Some((at, quest));
                }
                if row["became_complete"] == true {
                    objectives_complete = Some((at, quest));
                }
            }
            Some("quest_reward_confirmed") if quest.is_some() => reward = Some((at, quest)),
            Some(
                "quest_list_confirmed"
                | "quest_direct_offer_confirmed"
                | "quest_direct_dialog_confirmed",
            ) => interaction_response = Some((at, quest)),
            _ => {}
        }
    }
    let latest = |evidence: Option<(u64, Option<u64>)>| {
        evidence.map(|(at, quest)| {
            json!({
                "quest":quest,"unix_ms":at,
                "age_at_window_end_ms":end_ms.and_then(|end| end.checked_sub(at)),
            })
        })
    };
    json!({
        "last_credit_increase":latest(credit),
        "last_became_complete":latest(objectives_complete),
        "last_reward":latest(reward),
        "last_giver_response":latest(interaction_response),
    })
}
