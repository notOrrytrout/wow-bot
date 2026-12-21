use super::*;
use wow_infra::logging::structured::connection_path;

pub(super) fn status(m: &ArgMatches, paths: &AppPaths, lane: u64, offline: bool) -> Result<()> {
    let raw = read_json(&connection_path(&paths.state, wow_domain::LaneId(lane)))
        .context("snapshot_unavailable")?;
    let report = assess(raw, lane, val(m, "run"), offline, now())?;
    emit(m, &report)?;
    if !offline && report["ready_for_player_commands"] != true {
        eprintln!(
            "Connection check failed: {}",
            report["guidance"].as_str().unwrap_or_default()
        );
        bail!("assertion_failed");
    }
    Ok(())
}

fn assess(mut v: Value, lane: u64, run: Option<&str>, offline: bool, now: u64) -> Result<Value> {
    anyhow::ensure!(
        v["format_version"] == 1
            && v["lane"] == lane
            && v["run_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && run.is_none_or(|r| r == id)),
        "snapshot_unavailable"
    );
    let age = now.checked_sub(v["unix_ms"].as_u64().context("snapshot_unavailable")?);
    let stale = age.is_none_or(|a| a > 12000);
    let guidance = if offline {
        "Saved observations only. Live readiness is unknown."
    } else if stale {
        "The supervisor report is stale. Check the supervisor and data directory."
    } else if v["status"] == "stopped" {
        "Supervisor stopped."
    } else if v["listeners_ready"] != true {
        "Wait for the proxy listeners or check startup errors."
    } else if v["worker_ready"] != true {
        "Check worker startup and the selected lane."
    } else if v["player_bridge"] != true {
        "No configured player attached. Check expected_realmlist and the account roster, then reconnect."
    } else if v["session_connected"] != true
        || v["in_world"] != true
        || v["status"] != "player_in_world"
    {
        "Wait for confirmed character entry into the world."
    } else {
        ""
    };
    v["offline"] = json!(offline);
    v["stale"] = json!(stale);
    v["age_ms"] = json!(age);
    v["ready_for_player_commands"] = json!((!offline).then_some(guidance.is_empty()));
    v["guidance"] = json!(guidance);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Value {
        json!({"format_version":1,"lane":1,"run_id":"r","unix_ms":100,"listeners_ready":true,"worker_ready":true,"player_bridge":true,"in_world":true,"session_connected":true,"status":"player_in_world","bot_allowed":false})
    }
    #[test]
    fn connection_requires_fresh_player_evidence() {
        assert_eq!(
            assess(sample(), 1, None, false, 101).unwrap()["ready_for_player_commands"],
            true
        );
        for key in [
            "listeners_ready",
            "worker_ready",
            "player_bridge",
            "in_world",
            "session_connected",
        ] {
            let mut v = sample();
            v[key] = Value::Null;
            assert_eq!(
                assess(v, 1, None, false, 101).unwrap()["ready_for_player_commands"],
                false,
                "{key}"
            );
        }
        for time in [99, 12101] {
            assert_eq!(
                assess(sample(), 1, None, false, time).unwrap()["ready_for_player_commands"],
                false
            );
        }
    }
    #[test]
    fn connection_retained_evidence_is_never_live() {
        assert!(assess(sample(), 2, None, false, 100).is_err());
        assert!(assess(sample(), 1, Some("other"), true, 100).is_err());
        assert!(
            assess(sample(), 1, Some("r"), true, 100).unwrap()["ready_for_player_commands"]
                .is_null()
        );
        let mut v = sample();
        v["status"] = json!("stopped");
        assert_eq!(
            assess(v, 1, None, false, 100).unwrap()["ready_for_player_commands"],
            false
        );
    }
}
