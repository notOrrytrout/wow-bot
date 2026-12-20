//! One local operator request to an already authorized worker. Never connects to the realm.
use super::{
    AppPaths, ArgMatches, Op, emit, events, need, now, read_json, read_snapshot, request, seconds,
    snapshot_age, val,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};
use wow_domain::{DebugGameplayAction, DebugGameplayRequest, EntityId, Vec3, WorkerGeneration};

pub fn schema() -> Value {
    json!({
        "format_version":1,
        "topic":"debug.action_submit",
        "requires":["--execute","--input","explicit lane or bot selector","supervisor debug opt-in","authorized in-world session"],
        "actions":{
            "cast_self":["spell"],
            "fish":[],
            "craft":["recipe"],
            "pet_follow":["pet"],
            "use_backpack_item":["item","item_guid","backpack_slot","channel_spell","arrival"]
        },
        "result":"queued is not applied; the terminal worker observation is separate",
        "outcomes":{
            "fish":"cast result only; this does not collect loot",
            "craft":"one cast; a successful result requires the cast and resulting inventory increase",
            "pet_follow":"transport acceptance only; pet movement is not confirmed"
        }
    })
}

fn check(action: &DebugGameplayAction) -> Result<()> {
    match action {
        DebugGameplayAction::Fish => {}
        DebugGameplayAction::Craft { recipe } => ensure!(
            wow_policy::gathering::crafting::craft_recipe(*recipe).is_some(),
            "craft_recipe_unverified"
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

fn terminal_record(batch: &[Value], id: u64) -> Option<&Value> {
    batch.iter().find(|v| {
        v["stream"] == "transitions"
            && v["record_type"] == "debug_action_status"
            && v["request_id"].as_u64() == Some(id)
            && v["terminal"] == true
    })
}

pub fn run(
    args: &ArgMatches,
    paths: &AppPaths,
    selector: Option<&str>,
    offline: bool,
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
    let action = serde_json::from_value(read_json(Path::new(need(args, "input")?))?)
        .context("invalid_debug_action")?;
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
        snapshot["run_id"].as_str() == Some(run)
            && snapshot_age(&snapshot["unix_ms"]).is_some_and(|age| age <= 2000),
        "snapshot_unavailable"
    );
    ensure!(snapshot["in_world"] == true, "debug_session_unavailable");
    let worker = snapshot["worker"]
        .as_u64()
        .context("snapshot_unavailable")?;
    let mut history = events::History::default();
    // Start at the current end to avoid matching a previous request.
    history.read(&paths.logs, lane, Some(run))?;

    let start_ms = now();
    let id = start_ms.wrapping_shl(22) | u64::from(std::process::id() & 0x3f_ffff);
    let queued = request(
        &paths.root,
        Op::DebugAction(DebugGameplayRequest {
            request_id: id,
            expires_unix_ms: start_ms.saturating_add(5_000),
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
        std::thread::sleep(Duration::from_millis(100));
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
