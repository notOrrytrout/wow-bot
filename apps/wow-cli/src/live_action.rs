//! One local operator request to an already authorized worker. Never connects to the realm.
use super::{AppPaths, ArgMatches, Op, emit, events, now, read_snapshot, request, seconds, val};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::Read,
    path::Path,
    time::{Duration, Instant},
};
const MAX_ACTION_BYTES: usize = 8 * 1024;

use wow_domain::gathering::ProfessionItemSelection;
use wow_domain::{
    DebugEmote, DebugGameplayAction, DebugGameplayRequest, DebugPosture, EntityId,
    MAX_DEBUG_HOLD_SECONDS, Vec3, WorkerGeneration,
};

/// Parse aliases through the exact same closed enum as JSON debug requests.
pub fn parse_emote_name(name: &str) -> std::result::Result<DebugEmote, String> {
    serde_json::from_value(Value::String(name.to_owned()))
        .map_err(|_| format!("unsupported emote; use one of {}", json!(DebugEmote::ALL)))
}

pub fn is_alias(op: &str) -> bool {
    matches!(op, "emote" | "hold" | "sit" | "stand" | "replan-route")
}

pub fn alias_description(op: &str) -> &'static str {
    match op {
        "emote" => "Send one named self emote through the existing local debug action path",
        "hold" => "Request a bounded local hold",
        "sit" => "Request one sitting posture change",
        "stand" => "Request one standing posture change",
        "replan-route" => "Replan the current route without choosing a new destination",
        _ => "Typed local debug action",
    }
}

pub fn alias_action(op: &str, args: &ArgMatches) -> Result<DebugGameplayAction> {
    let action = match op {
        "emote" => DebugGameplayAction::Emote {
            emote: *args
                .get_one::<DebugEmote>("emote")
                .context("invalid_arguments")?,
        },
        "hold" => DebugGameplayAction::Hold {
            seconds: *args
                .get_one::<u16>("seconds")
                .context("invalid_arguments")?,
        },
        "sit" => DebugGameplayAction::Posture {
            posture: DebugPosture::Sit,
        },
        "stand" => DebugGameplayAction::Posture {
            posture: DebugPosture::Stand,
        },
        "replan-route" => DebugGameplayAction::ReplanRoute {},
        _ => anyhow::bail!("invalid_arguments"),
    };
    check(&action)?;
    Ok(action)
}

pub fn schema() -> Value {
    json!({
        "format_version":1,
        "topic":"debug.action_submit",
        "requires":["--execute","exactly one of --input or --action-json","explicit lane or bot selector","supervisor debug opt-in","authorized in-world session"],
        "actions":{
            "cast_self":["spell"],
            "emote":["emote"],
            "hold":["seconds"],
            "posture":["posture"],
            "replan_route":[],
            "fish":[],
            "gather_profession":["profession","resource (required for mining/herbalism)"],
            "level_profession":["recipe","target_rank","max_crafts","max_material_copper (optional, default zero)"],
            "craft":["recipe"],
            "process_profession_item":["operation","item","item_guid","backpack_slot","stack_count"],
            "enchant_equipment":["spell","item_guid","expected_current_enchant"],
            "pet_follow":["pet"],
            "vendor_list":["vendor"],
            "vendor_buy":["vendor","item","slot","lots","max_total_copper"],
            "vendor_sell":["vendor","item","item_guid","count","min_total_copper"],
            "use_backpack_item":["item","item_guid","backpack_slot","channel_spell","arrival"]
        },
        "emote_names":DebugEmote::ALL,
        "posture_names":DebugPosture::ALL,
        "hold_seconds":{"min":1,"max":MAX_DEBUG_HOLD_SECONDS},
        "result":"queued is not applied; the terminal worker observation is separate",
        "outcomes":{
            "gather_profession":"installs a replacement mission; does not confirm gathering or loot",
            "level_profession":"installs a bounded replacement mission; does not confirm skill gains",
            "fish":"cast result only; this does not collect loot",
            "craft":"one cast; a successful result requires the cast and resulting inventory increase",
            "process_profession_item":"one disenchant, milling, or prospecting cast; consumes the selected input and confirms its matching loot window, not the specific output",
            "enchant_equipment":"one reviewed permanent enchant; requires matching cast and observed permanent ID on the exact item GUID; expected_current_enchant 0 requires a proven empty slot",
            "pet_follow":"transport acceptance only; pet movement is not confirmed",
            "emote":"one self emote by closed name; transport acceptance only, visible animation is not confirmed",
            "hold":"bounded local hold; safety and recovery can preempt it",
            "posture":"one requested posture change; use terminal evidence to distinguish transport acceptance from observed posture",
            "replan_route":"request recalculation of the retained semantic destination; does not confirm arrival",
            "vendor_buy":"one observed vendor offer; explicit total copper cap; success requires observed backpack and copper deltas",
            "vendor_sell":"one exact unprotected backpack stack; explicit minimum total copper; success requires observed backpack and copper deltas"
        }
    })
}

fn check(action: &DebugGameplayAction) -> Result<()> {
    match action {
        DebugGameplayAction::GatherProfession {
            profession,
            resource,
        } => {
            use wow_domain::DebugGatherProfession::*;
            let has_resource = resource
                .as_ref()
                .is_some_and(|resource| !resource.trim().is_empty() && resource.len() <= 128);
            ensure!(
                match profession {
                    Mining | Herbalism => has_resource,
                    Fishing | Skinning => resource.is_none(),
                },
                "invalid_arguments"
            );
        }
        DebugGameplayAction::LevelProfession {
            recipe,
            target_rank,
            max_crafts,
            ..
        } => {
            ensure!(
                wow_policy::gathering::crafting::craft_recipe(*recipe).is_some()
                    && wow_domain::valid_profession_level_bounds(*target_rank, *max_crafts),
                "invalid_profession_level"
            );
        }
        DebugGameplayAction::Hold { seconds } => ensure!(
            wow_domain::valid_debug_hold_seconds(*seconds),
            "invalid_arguments"
        ),
        DebugGameplayAction::Fish
        | DebugGameplayAction::Emote { .. }
        | DebugGameplayAction::Posture { .. }
        | DebugGameplayAction::ReplanRoute {} => {}
        DebugGameplayAction::VendorList { vendor } => {
            ensure!(*vendor != EntityId(0), "invalid_arguments")
        }
        DebugGameplayAction::VendorBuy {
            vendor,
            item,
            lots,
            max_total_copper,
            ..
        } => ensure!(
            *vendor != EntityId(0) && *item != 0 && *max_total_copper > 0 && *lots == 1,
            "invalid_arguments"
        ),
        DebugGameplayAction::VendorSell {
            vendor,
            item,
            item_guid,
            count,
            min_total_copper,
        } => ensure!(
            *vendor != EntityId(0)
                && *item != 0
                && *item_guid != EntityId(0)
                && *min_total_copper > 0
                && (1..=wow_domain::MAX_DEBUG_VENDOR_QUANTITY).contains(count),
            "invalid_arguments"
        ),
        DebugGameplayAction::Craft { recipe } => ensure!(
            wow_policy::gathering::crafting::craft_recipe(*recipe).is_some(),
            "craft_recipe_unverified"
        ),
        DebugGameplayAction::ProcessProfessionItem {
            operation,
            item,
            item_guid,
            backpack_slot,
            stack_count,
        } => {
            let selection = ProfessionItemSelection {
                item: *item,
                item_guid: *item_guid,
                backpack_slot: *backpack_slot,
                stack_count: *stack_count,
            };
            ensure!(
                selection.valid_for(*operation),
                "processing_exact_stack_required"
            );
            ensure!(
                wow_policy::gathering::processing::minimum_skill(*operation, *item).is_some(),
                "processing_item_ineligible"
            );
        }
        DebugGameplayAction::EnchantEquipment {
            spell, item_guid, ..
        } => ensure!(
            *item_guid != EntityId(0)
                && wow_policy::gathering::enchanting::reviewed_enchant(*spell).is_some(),
            "enchant_recipe_or_item_unverified"
        ),
        DebugGameplayAction::PetFollow { pet } => ensure!(*pet != EntityId(0), "invalid_arguments"),
        DebugGameplayAction::CastSelf { spell } => {
            ensure!(*spell != 0, "invalid_arguments");
        }
        DebugGameplayAction::UseBackpackItem {
            item,
            item_guid,
            channel_spell,
            arrival,
            ..
        } => {
            let Vec3 { x, y, z } = arrival.point;
            ensure!(
                *item != 0
                    && *item_guid != EntityId(0)
                    && *channel_spell != 0
                    && [x, y, z, arrival.orientation]
                        .into_iter()
                        .all(f32::is_finite),
                "invalid_arguments"
            );
        }
    }
    Ok(())
}

fn read_action(input: Option<&Path>, inline: Option<&str>) -> Result<DebugGameplayAction> {
    let mut file_bytes = Vec::new();
    let bytes = match (input, inline) {
        (Some(path), None) => {
            File::open(path)?
                .take((MAX_ACTION_BYTES + 1) as u64)
                .read_to_end(&mut file_bytes)?;
            file_bytes.as_slice()
        }
        (None, Some(json)) => json.as_bytes(),
        _ => anyhow::bail!("invalid_arguments"),
    };
    ensure!(bytes.len() <= MAX_ACTION_BYTES, "invalid_debug_action");
    serde_json::from_slice(bytes).context("invalid_debug_action")
}

fn terminal_record(batch: &[Value], id: u64) -> Option<&Value> {
    batch.iter().find(|v| {
        v["stream"] == "transitions"
            && v["record_type"] == "debug_action_status"
            && v["request_id"].as_u64() == Some(id)
            && v["terminal"] == true
    })
}

fn snapshot_current(timestamp: &Value, now_ms: u64) -> bool {
    timestamp
        .as_u64()
        .and_then(|t| now_ms.checked_sub(t))
        .is_some_and(|age| age <= 2_000)
}

pub fn run(
    args: &ArgMatches,
    paths: &AppPaths,
    selector: Option<&str>,
    offline: bool,
    inline_action: Option<&str>,
) -> Result<()> {
    ensure!(
        !offline
            && args.get_flag("execute")
            && !args.get_flag("dry-run")
            && !args.get_flag("follow")
            && val(args, "fields").is_none(),
        "invalid_arguments"
    );
    let selector = selector.context("invalid_arguments")?;
    let timeout = seconds(args, "timeout", 40)?;
    ensure!((1..=60).contains(&timeout), "invalid_arguments");
    let action = read_action(val(args, "input").map(Path::new), inline_action)?;
    check(&action)?;

    let status = request(&paths.root, Op::Status, Some(selector))?;
    ensure!(
        status["debug_actions_enabled"] == true,
        "debug_actions_disabled"
    );
    let lane = status["lane"].as_u64().context("invalid_operator_reply")?;
    let run = status["run_id"]
        .as_str()
        .context("invalid_operator_reply")?;
    let snapshot = read_snapshot(paths, lane).context("snapshot_unavailable")?;
    ensure!(
        snapshot["run_id"].as_str() == Some(run),
        "snapshot_unavailable"
    );
    ensure!(snapshot["in_world"] == true, "debug_session_unavailable");
    let worker = snapshot["worker"]
        .as_u64()
        .context("snapshot_unavailable")?;
    let mut history = events::History::default();
    // Start at the current end to avoid matching a previous request.
    let structured = status["debug_receipts"] == true;
    if !structured {
        history.read(&paths.logs, lane, Some(run))?;
    }

    let start_ms = now();
    ensure!(
        snapshot_current(&snapshot["unix_ms"], start_ms),
        "snapshot_unavailable"
    );
    let id = start_ms.wrapping_shl(22) | u64::from(std::process::id() & 0x3f_ffff);
    let queued = request(
        &paths.root,
        Op::DebugAction(DebugGameplayRequest {
            request_id: id,
            expires_unix_ms: start_ms
                .saturating_add(DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS),
            expected_run_id: run.to_owned(),
            expected_worker: WorkerGeneration(worker),
            action,
        }),
        Some(selector),
    )?;
    ensure!(
        queued["queued"] == true && queued["request_id"].as_u64() == Some(id),
        "invalid_operator_reply"
    );
    if queued["lane"].as_u64() != Some(lane)
        || queued["run_id"].as_str().is_some_and(|id| id != run)
    {
        return emit(
            args,
            &json!({"queued":true,"request_id":id,"outcome":"unknown","reason":"supervisor_changed"}),
        );
    }
    let deadline = Instant::now() + Duration::from_secs(timeout);
    while Instant::now() < deadline {
        if structured {
            if let Ok(result) = request(
                &paths.root,
                Op::ActionStatus { request_id: id },
                Some(selector),
            ) {
                let receipt = &result["receipt"];
                if receipt["run_id"] == run
                    && receipt["request_id"].as_u64() == Some(id)
                    && receipt["terminal"] == true
                {
                    return emit(
                        args,
                        &json!({"queued":true,"request_id":id,"outcome":"worker_reported","phase":receipt["phase"],"completion_evidence":receipt["completion_evidence"],"result":receipt}),
                    );
                }
            }
            std::thread::sleep(
                Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
            );
            continue;
        }
        let batch = match history.read(&paths.logs, lane, Some(run)) {
            Ok(batch) => batch,
            Err(_) => {
                return emit(
                    args,
                    &json!({"queued":true,"request_id":id,"outcome":"unknown","reason":"result_unavailable"}),
                );
            }
        };
        if let Some(event) = terminal_record(&batch, id) {
            return emit(
                args,
                &json!({"queued":true,"request_id":id,"outcome":"worker_reported","result":event}),
            );
        }
        std::thread::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
    emit(
        args,
        &json!({"queued":true,"request_id":id,"outcome":"unknown","reason":"result_timeout",
        "quality":history.quality()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operator_snapshot_must_have_a_valid_recent_timestamp() {
        for (timestamp, current) in [
            (json!(8000), true),
            (json!(7999), false),
            (json!(10000), true),
            (json!(10001), false),
            (Value::Null, false),
        ] {
            assert_eq!(snapshot_current(&timestamp, 10000), current);
        }
    }

    #[test]
    fn bounded_control_payloads_admit_only_closed_shapes() {
        for input in [
            r#"{"type":"hold","seconds":1}"#,
            r#"{"type":"hold","seconds":30}"#,
            r#"{"type":"posture","posture":"sit"}"#,
            r#"{"type":"posture","posture":"stand"}"#,
            r#"{"type":"replan_route"}"#,
        ] {
            let action = read_action(None, Some(input)).unwrap();
            assert!(check(&action).is_ok());
            assert_eq!(
                serde_json::to_value(action).unwrap(),
                serde_json::from_str::<Value>(input).unwrap()
            );
        }
        for input in [
            r#"{"type":"hold","seconds":0}"#,
            r#"{"type":"hold","seconds":31}"#,
            r#"{"type":"hold","seconds":1,"force":true}"#,
            r#"{"type":"posture","posture":"sleep"}"#,
            r#"{"type":"posture","posture":1}"#,
            r#"{"type":"replan_route","destination":{"x":1}}"#,
            r#"{"type":"follow_selected_group_member"}"#,
            r#"{"type":"follow_selected_group_member","target":123}"#,
        ] {
            assert!(
                read_action(None, Some(input))
                    .and_then(|action| check(&action))
                    .is_err(),
                "accepted {input}"
            );
        }
    }

    #[test]
    fn emote_debug_action_accepts_only_named_single_self_emotes() {
        let names = schema()["emote_names"].as_array().unwrap().clone();
        assert_eq!(names.len(), 8);
        for name in names {
            let input = json!({"type":"emote", "emote":name}).to_string();
            let action = read_action(None, Some(&input)).expect("advertised emote must be typed");
            assert!(matches!(action, DebugGameplayAction::Emote { .. }));
            assert!(check(&action).is_ok());
            assert_eq!(
                serde_json::to_value(&action).unwrap(),
                serde_json::from_str::<Value>(&input).unwrap()
            );
        }
        for input in [
            r#"{"type":"emote","emote":"unknown"}"#,
            r#"{"type":"emote","emote":1}"#,
            r#"{"type":"emote","emote":"wave","target":123}"#,
            r#"{"type":"emote","emote":"wave","text":"hello"}"#,
            r#"{"type":"emote","emote":"wave","id":3}"#,
            r#"{"type":"emote","emote":"wave","count":2}"#,
            r#"{"type":"emote","emote":["wave","bow"]}"#,
        ] {
            assert!(
                read_action(None, Some(input)).is_err(),
                "unexpected emote payload accepted: {input}"
            );
        }
    }

    #[test]
    fn only_a_matching_terminal_worker_event_completes_wait() {
        let event = |id, terminal| {
            json!({
                "stream":"transitions","record_type":"debug_action_status","request_id":id,"terminal":terminal
            })
        };
        assert!(terminal_record(&[event(7, false), event(8, true)], 7).is_none());
        assert_eq!(
            terminal_record(&[event(7, false), event(7, true)], 7),
            Some(&event(7, true))
        );
    }
}
