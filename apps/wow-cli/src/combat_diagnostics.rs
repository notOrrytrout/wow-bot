//! Read-only views of retained gameplay evidence. Do not re-run policy here.
use serde_json::{Value, json};

pub fn has_evidence(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Object(fields) => fields.is_empty() || fields.values().any(has_evidence),
        _ => true,
    }
}

pub fn view(snap: &Value, group: &str, op: &str) -> Option<Value> {
    let combat = &snap["combat"];
    let character = &snap["character"];
    let rotation = &combat["rotation"];
    let data = match (group, op) {
        ("combat", "rotation") => rotation.clone(),
        ("combat", "candidates") => rotation["candidates"].clone(),
        ("combat", "rejected") => rotation["candidates"]
            .as_array()
            .map(|rows| {
                Value::Array(
                    rows.iter()
                        .filter(|row| row["status"] == "rejected")
                        .cloned()
                        .collect(),
                )
            })
            .unwrap_or_default(),
        ("combat", "resources") => json!({
            "observed_power": character["power"],
            "observed_health": character["health"],
            "resource_evidence": combat["resources"],
        }),
        ("combat", "cooldowns") => json!({
            "observed_spell_cooldowns": character["cooldowns"],
            "readiness_evidence": combat["cooldowns"],
        }),
        ("combat", "explain") => json!({
            "class_id": character["class_id"],
            "specialization": character["specialization_tree"],
            "role": combat["role"],
            "current_target": combat["target"],
            "in_combat": combat["in_combat"],
            "observed_form": combat["form"],
            "observed_pet": combat["pet"],
            "observed_totems": combat["totem_slots"],
            "observed_cast": combat["cast"],
            "observed_power": character["power"],
            "retained_equipment": character["equipment"],
            "retained_buff_spell_ids": character["buffs"],
            "rotation": rotation,
            "pending_action": combat["pending_action"],
            "last_confirmed_result": combat["last_confirmed_result"],
            "next_swing": combat["next_swing"],
        }),
        ("talents", "status") => json!({
            "class_id": character["class_id"],
            "level": character["level"],
            "state": snap["talent_progression"],
        }),
        ("talents", "build" | "available" | "next" | "validate") => {
            snap["talent_progression"][op].clone()
        }
        ("talents", "explain") => snap["talent_progression"].clone(),
        ("character", "progression") => snap["talent_progression"].clone(),
        ("training", "missing" | "affordable") => snap["training"][op].clone(),
        _ => return None,
    };
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unavailable_candidates_are_not_rejections_and_not_an_empty_list() {
        let legacy = json!({"combat":{"in_combat":false}});
        assert_eq!(view(&legacy, "combat", "rejected"), Some(Value::Null));
        let known = json!({"combat":{"rotation":{"candidates":[
            {"spell": 1, "status":"rejected","reason":"ability_cooldown_active"},
            {"spell": 2, "status":"unknown"},
            {"spell": 3, "status":"selected"}
        ]}}});
        assert_eq!(
            view(&known, "combat", "rejected"),
            Some(json!([
                {"spell": 1, "status":"rejected","reason":"ability_cooldown_active"}
            ]))
        );
    }

    #[test]
    fn explain_preserves_unknown_totem_slots_without_inventing_activity() {
        let input = json!({"combat":{"totem_slots":{
            "source":"server_totem_created","fire":{"spell":3599},"earth":null
        }}});
        let result = view(&input, "combat", "explain").unwrap();
        assert_eq!(result["observed_totems"]["fire"]["spell"], 3599);
        assert!(result["observed_totems"]["earth"].is_null());
        let legacy = view(&json!({"combat":{}}), "combat", "explain").unwrap();
        assert!(legacy["observed_totems"].is_null());
    }

    #[test]
    fn explain_keeps_warrior_next_swing_separate_from_other_casts() {
        let next_swing = json!({
            "pending": {"spell": 78, "status": "proxy_accepted_awaiting_swing"},
            "last_result": null
        });
        let snap = json!({"combat": {
            "next_swing": next_swing,
            "last_confirmed_result": {"spell": 6673, "status": "server_finished"}
        }});
        let result = view(&snap, "combat", "explain").unwrap();
        assert_eq!(result["next_swing"], next_swing);
        assert_eq!(result["last_confirmed_result"]["spell"], 6673);
        let legacy = view(&json!({"combat":{}}), "combat", "explain").unwrap();
        assert!(legacy["next_swing"].is_null());
    }

    #[test]
    fn retained_dispatch_does_not_imply_confirmation() {
        let input = json!({"combat":{"pending_action":{"spell":78,"status":"dispatched"}}});
        let view = view(&input, "combat", "explain").unwrap();
        assert_eq!(view["pending_action"]["status"], "dispatched");
        assert!(view["last_confirmed_result"].is_null());
        assert!(view["observed_form"].is_null());
    }
}
