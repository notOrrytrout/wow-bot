use super::*;
use wow_infra::logging::structured::connection_path;

pub(super) fn status(m: &ArgMatches, paths: &AppPaths, lane: u64, offline: bool) -> Result<()> {
    let raw = read_json(&connection_path(&paths.state, wow_domain::LaneId(lane)))
        .context("snapshot_unavailable")?;
    // A recorded timestamp cannot establish current connection readiness.
    // Query the isolated local operator status when supported. Without a
    // matching run/open generation route, report saved evidence only.
    let live = if offline {
        None
    } else {
        request(&paths.root, Op::Status, Some(&lane.to_string())).ok()
    };
    let report = assess(raw, lane, val(m, "run"), offline, now(), live.as_ref())?;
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

fn assess(
    mut v: Value,
    lane: u64,
    run: Option<&str>,
    offline: bool,
    now: u64,
    live: Option<&Value>,
) -> Result<Value> {
    anyhow::ensure!(
        v["format_version"] == 1
            && v["lane"] == lane
            && v["run_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && run.is_none_or(|r| r == id)),
        "snapshot_unavailable"
    );
    let age = now.checked_sub(v["unix_ms"].as_u64().context("snapshot_unavailable")?);
    let current = !offline
        && live.is_some_and(|status| {
            status["run_id"] == v["run_id"]
                && status["lane"] == lane
                && status["pause_command_routes"]
                    .as_array()
                    .is_some_and(|routes| {
                        routes.iter().any(|route| {
                            route["lane"] == lane
                                && route["state"] == "open"
                                && route["worker_generation"].as_u64().is_some()
                                && route["worker_generation"] == v["worker_generation"]
                        })
                    })
        });
    let stale = !current || age.is_none_or(|age| age > 12_000);
    let guidance = if offline {
        "Saved observations only. Live readiness is unknown."
    } else if !current {
        "Current supervisor run and worker route not verified. Showing saved observations only."
    } else if stale {
        "Current route verified, but the supervisor report is stale. Player readiness is unknown."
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
    v["current_supervisor_route_verified"] = json!(current);
    v["ready_for_player_commands"] = json!((!stale).then_some(guidance.is_empty()));
    v["guidance"] = json!(guidance);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Value {
        json!({"format_version":1,"lane":1,"run_id":"r","unix_ms":100,"listeners_ready":true,"worker_ready":true,"worker_generation":1,"player_bridge":true,"in_world":true,"session_connected":true,"status":"player_in_world","bot_allowed":false})
    }
    fn live() -> Value {
        json!({"run_id":"r","lane":1,"pause_command_routes":[{"lane":1,"state":"open","worker_generation":1}]})
    }
    #[test]
    fn connection_requires_current_generation_and_player_evidence() {
        assert_eq!(
            assess(sample(), 1, None, false, 101, Some(&live())).unwrap()["ready_for_player_commands"],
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
                assess(v, 1, None, false, 101, Some(&live())).unwrap()["ready_for_player_commands"],
                false,
                "{key}"
            );
        }
        assert_eq!(
            assess(sample(), 1, None, false, 12100, Some(&live())).unwrap()["ready_for_player_commands"],
            true
        );
        for time in [99, 12101] {
            let report = assess(sample(), 1, None, false, time, Some(&live())).unwrap();
            assert_eq!(report["stale"], true);
            assert_eq!(report["current_supervisor_route_verified"], true);
            assert!(report["ready_for_player_commands"].is_null());
        }
        assert!(
            assess(sample(), 1, None, false, 101, None).unwrap()["ready_for_player_commands"]
                .is_null()
        );
        let mut wrong = live();
        wrong["pause_command_routes"][0]["worker_generation"] = json!(2);
        assert!(assess(sample(), 1, None, false, 101, Some(&wrong)).unwrap()["ready_for_player_commands"].is_null());
    }
    #[test]
    fn connection_retained_evidence_is_never_live() {
        assert!(assess(sample(), 2, None, false, 100, Some(&live())).is_err());
        assert!(assess(sample(), 1, Some("other"), true, 100, None).is_err());
        assert!(
            assess(sample(), 1, Some("r"), true, 100, None).unwrap()["ready_for_player_commands"]
                .is_null()
        );
        let mut v = sample();
        v["status"] = json!("stopped");
        assert_eq!(
            assess(v, 1, None, false, 100, Some(&live())).unwrap()["ready_for_player_commands"],
            false
        );
    }
}
