use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use wow_domain::LaneId;
use wow_infra::logging::structured::{
    DiagnosticLogger, DiagnosticStream, MOVEMENT_STEP_REJECTED, diagnostic_path,
};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let parent = fs::canonicalize(std::env::temp_dir()).unwrap();
        let path = parent.join(format!(
            "wowctl-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn cli(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wowctl"));
        cmd.arg("--home").arg(&self.0);
        cmd
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn file_count(path: &Path) -> usize {
    fs::read_to_string(path).unwrap_or_default().lines().count()
}

#[test]
fn terminal_rejection_reaches_cli_without_another_record_or_shutdown() {
    let fixture = Fixture::new();
    let lane = LaneId(7);
    let stream = DiagnosticStream::Navigation;
    let log = diagnostic_path(&fixture.0.join("logs"), stream, lane);
    let logger = DiagnosticLogger::new("synthetic-run", [(stream, lane, log.clone())]);
    logger.record(stream, lane, "run_started", json!({}));
    let deadline = Instant::now() + Duration::from_secs(3);
    while file_count(&log) == 0 {
        assert!(Instant::now() < deadline, "first record did not publish");
        std::thread::sleep(Duration::from_millis(10));
    }
    logger.record(stream, lane, "movement_step_selected", json!({}));
    let waiting = fixture
        .cli()
        .args([
            "events",
            "wait",
            "--lane",
            "7",
            "--run",
            "synthetic-run",
            "--type",
            "movement.step_rejected",
            "--timeout",
            "3",
            "--since",
            "10s",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    logger.record(
        stream,
        lane,
        MOVEMENT_STEP_REJECTED,
        json!({"reason":"NoRoute"}),
    );
    // The logger is still alive and has not processed a flush or any later movement.
    let event = success(waiting.wait_with_output().unwrap());
    assert_eq!(event["record_type"], "movement_step_rejected");
    assert_eq!(event["reason"], "NoRoute");
    assert_eq!(file_count(&log), 3);
    drop(logger);
}

#[test]
fn bounded_operator_wait_and_tail_end_without_gameplay() {
    let fixture = Fixture::new();
    let lane = LaneId(7);
    let stream = DiagnosticStream::Navigation;
    let log = diagnostic_path(&fixture.0.join("logs"), stream, lane);
    let logger = DiagnosticLogger::new("synthetic-run", [(stream, lane, log)]);
    logger.record(stream, lane, "run_started", json!({}));
    logger.flush();
    for (op, code) in [("wait", 5), ("tail", 0)] {
        let output = fixture
            .cli()
            .args([
                "events",
                op,
                "7",
                "--offline",
                "--run",
                "synthetic-run",
                "--type",
                "movement_step_rejected",
                "--timeout",
                "1",
                "--json",
            ])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{op}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn offline_explanation_never_mixes_snapshot_and_events_from_different_runs() {
    use wow_infra::logging::structured::diagnostic_snapshot_path;

    let fixture = Fixture::new();
    let logs = fixture.0.join("logs");
    let lane = LaneId(7);
    let stream = DiagnosticStream::Navigation;
    let log = diagnostic_path(&logs, stream, lane);
    let snapshot = diagnostic_snapshot_path(&logs, lane);
    fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
    fs::write(
        snapshot,
        json!({"format_version":1,"run_id":"older", "lane":7,"unix_ms":1,
            "mission":{"kind":"older-mission"},"navigation":{"movement":{"id":1}}})
        .to_string(),
    )
    .unwrap();
    let logger = DiagnosticLogger::new("recent", [(stream, lane, log)]);
    logger.record(
        stream,
        lane,
        MOVEMENT_STEP_REJECTED,
        json!({"movement_id":2,"reason":"NoRoute"}),
    );
    logger.flush();
    let output = success(
        fixture
            .cli()
            .args(["why", "--offline", "--lane", "7", "--json"])
            .output()
            .unwrap(),
    );

    assert!(output["mission"].is_null());
    assert_eq!(output["navigation"]["last_rejection"]["movement_id"], 2);
}

#[test]
fn bundle_does_not_copy_raw_capture_data() {
    let fixture = Fixture::new();
    let lane = LaneId(7);
    let stream = DiagnosticStream::Navigation;
    let logger = DiagnosticLogger::new(
        "synthetic-secret-name",
        [
            (
                stream,
                lane,
                diagnostic_path(&fixture.0.join("logs"), stream, lane),
            ),
            (
                DiagnosticStream::Transition,
                lane,
                diagnostic_path(&fixture.0.join("logs"), DiagnosticStream::Transition, lane),
            ),
        ],
    );
    logger.snapshot(lane, json!({"credential":"synthetic-secret-snapshot"}));
    logger.record(
        stream,
        lane,
        MOVEMENT_STEP_REJECTED,
        json!({"reason":"NoRoute","message":"synthetic-secret-message",
            "chat":"synthetic-secret-chat","packet":[1,2,3],"from":{"x":42}}),
    );
    logger.flush();
    let path = fixture.0.join("bundle");
    let result = success(
        fixture
            .cli()
            .args([
                "debug",
                "bundle",
                "--lane",
                "7",
                "--run",
                "synthetic-secret-name",
                "--output",
            ])
            .arg(&path)
            .output()
            .unwrap(),
    );
    assert_eq!(result["records"], 1);
    assert!(!path.join("snapshot.json").exists());
    for entry in fs::read_dir(&path).unwrap() {
        let body = fs::read_to_string(entry.unwrap().path()).unwrap();
        assert!(!body.contains("synthetic-secret"));
        assert!(!body.contains(r#""packet""#));
        assert!(!body.contains(r#""from""#));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}

#[test]
fn unsupported_offline_commands_fail_before_socket_use() {
    let fixture = Fixture::new();
    for args in [
        &["bot", "pause", "example", "--fields", "missing"][..],
        &["config", "diff", "--offline", "--config", "missing.toml"][..],
    ] {
        let result = fixture.cli().args(args).output().unwrap();
        assert_eq!(result.status.code(), Some(2));
        assert!(result.stdout.is_empty());
        let error: Value = serde_json::from_slice(&result.stderr).unwrap();
        assert_eq!(error["error"]["code"], "invalid_arguments");
    }
}

#[test]
fn requested_schema_is_distinct_and_unknown_topic_errors() {
    let fixture = Fixture::new();
    let result = success(
        fixture
            .cli()
            .args(["schema", "navigation.step_rejected", "--json"])
            .output()
            .unwrap(),
    );
    assert!(
        result["fields"]
            .as_array()
            .unwrap()
            .contains(&json!("reason"))
    );
    assert_eq!(
        fixture
            .cli()
            .args(["schema", "unsupported", "--json"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
}

#[cfg(unix)]
#[test]
fn binary_reads_live_snapshot_from_synthetic_supervisor_socket() {
    use std::{
        io::{Read, Write},
        os::unix::{fs::DirBuilderExt, net::UnixListener},
    };
    use wow_infra::logging::structured::diagnostic_snapshot_path;

    let home = Fixture::new();
    // macOS has a 104-byte sun_path. The dedicated fixture uses a short
    // absolute temporary location even if TMPDIR points inside /var/folders.
    let base = PathBuf::from("/private/tmp");
    let base = if base.exists() {
        base
    } else {
        fs::canonicalize("/tmp").unwrap()
    };
    let short = Fixture(
        base.join(home.0.file_name().unwrap())
            .with_extension("sock"),
    );
    let dir = short.0.join("state/operator");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .unwrap();
    let listener = UnixListener::bind(dir.join("ctl")).unwrap();
    let lane = LaneId(7);
    let path = diagnostic_snapshot_path(&short.0.join("logs"), lane);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        serde_json::to_vec(&json!({
            "format_version":1,"run_id":"synthetic","lane":7,"in_world":true,
            "unix_ms":wow_domain::time::Millis::wall_clock_now().0,
            "navigation":{"route":null},"character":{"level":4}
        }))
        .unwrap(),
    )
    .unwrap();
    let fake = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = String::new();
        socket.read_to_string(&mut request).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&request).unwrap(),
            json!({"version":1,"operation":"status","selector":"synthetic"})
        );
        socket
            .write_all(br#"{"version":1,"run_id":"synthetic","lane":7,"lanes":[7]}"#)
            .unwrap();
    });
    let selected = success(
        short
            .cli()
            .args([
                "bot",
                "snapshot",
                "synthetic",
                "--include",
                "navigation",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    fake.join().unwrap();
    assert_eq!(selected["lane"], 7);
    assert_eq!(selected["run_id"], "synthetic");
    assert_eq!(selected["offline"], false);
    assert_eq!(selected["navigation"], json!({"route":null}));
    assert!(selected.get("character").is_none());
}

#[test]
fn model_preview_uses_the_real_validator_without_dispatching() {
    let fixture = Fixture::new();
    let state = fixture.0.join("state.json");
    let proposal = fixture.0.join("proposal.json");
    let simulated = json!({
        "version":1, "revision":7, "in_world":true, "stage":"act",
        "allow_item":true, "allow_cast":true, "known_spells":[41],
        "backpack":[{"item":12,"guid":34,"slot":2,"count":1}]
    });
    fs::write(&state, simulated.to_string()).unwrap();
    let run = |revision, action: Value| {
        fs::write(
            &proposal,
            json!({"version":1,"observed_revision":revision,"action":action}).to_string(),
        )
        .unwrap();
        success(
            fixture
                .cli()
                .args(["debug", "action-preview", "--offline", "--fixture"])
                .arg(&state)
                .arg("--input")
                .arg(&proposal)
                .arg("--json")
                .output()
                .unwrap(),
        )
    };
    let item = json!({"type":"use_backpack_item","item":12,"guid":34,"slot":2});
    let accepted = run(7, item.clone());
    assert_eq!(accepted["outcome"], "would_accept");
    assert_eq!(accepted["dispatched"], false);
    assert_eq!(run(6, item.clone())["detail"]["code"], "stale_state");
    let wrong_slot = json!({"type":"use_backpack_item","item":12,"guid":34,"slot":3});
    assert_eq!(run(7, wrong_slot)["detail"]["code"], "stale_item_instance");
    assert_eq!(
        run(7, json!({"type":"cast_self","spell":42}))["detail"]["code"],
        "unknown_spell"
    );
    assert_eq!(
        run(7, json!({"type":"cast_self","spell":41}))["outcome"],
        "would_accept"
    );
    assert_eq!(
        run(7, json!({"type":"stop_movement"}))["detail"]["code"],
        "permission_denied"
    );
    let mut disconnected = simulated;
    disconnected["in_world"] = false.into();
    fs::write(&state, disconnected.to_string()).unwrap();
    assert_eq!(run(7, item)["detail"]["code"], "not_in_world");
}

#[test]
fn model_preview_rejects_live_mode_and_unlisted_or_privileged_input() {
    let fixture = Fixture::new();
    let state = fixture.0.join("state.json");
    let proposal = fixture.0.join("proposal.json");
    fs::write(
        &state,
        r#"{"version":1,"revision":7,"in_world":true,"stage":"act"}"#,
    )
    .unwrap();
    let output = fixture
        .cli()
        .args(["debug", "action-preview", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    for request in [
        json!({"version":1,"observed_revision":7,"action":{"type":"raw","opcode":0}}),
        json!({"version":1,"observed_revision":7,"action":{"type":"stop_movement"},"origin":"Operator"}),
        json!({"version":1,"observed_revision":7,"action":{"type":"stop_movement","destination":"remote"}}),
    ] {
        fs::write(&proposal, request.to_string()).unwrap();
        let output = fixture
            .cli()
            .args(["debug", "action-preview", "--offline", "--fixture"])
            .arg(&state)
            .arg("--input")
            .arg(&proposal)
            .arg("--json")
            .output()
            .unwrap();
        assert!(!output.status.success());
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "invalid_debug_proposal");
    }
}

#[test]
fn offline_debug_hooks_move_cast_and_verify_mock_home_arrival() {
    let fixture = Fixture::new();
    let state = fixture.0.join("state.json");
    let script = fixture.0.join("script.json");
    fs::write(&state, include_bytes!("fixtures/mock-actions-state.json")).unwrap();
    fs::write(&script, include_bytes!("fixtures/mock-actions-script.json")).unwrap();
    let run = || {
        success(
            fixture
                .cli()
                .args(["debug", "action-run", "--offline", "--fixture"])
                .arg(&state)
                .arg("--input")
                .arg(&script)
                .arg("--json")
                .output()
                .unwrap(),
        )
    };
    let first = run();
    assert_eq!(first, run(), "fixture execution is deterministic");
    assert_eq!(first["completed"], true);
    assert_eq!(first["dispatched"], false);
    assert_eq!(
        first["steps"][0]["state"]["position"]["point"]["x"].as_f64(),
        Some(10.0)
    );
    assert_eq!(
        first["steps"][1]["result"]["detail"]["type"],
        "cast_finished"
    );
    assert_eq!(first["steps"][1]["state"]["revision"], 10);
    assert_eq!(
        first["steps"][2]["result"]["detail"]["position_changed"],
        true
    );
    assert_eq!(first["final"]["position"]["map"], 2);
    assert_eq!(
        first["final"]["position"]["point"],
        json!({"x":20.0,"y":30.0,"z":5.0})
    );
    assert_eq!(first["final"]["revision"], 13);
    assert_eq!(
        first["steps"][2]["result"]["detail"]["channel_finished"],
        true
    );
    assert_eq!(
        first["steps"][2]["result"]["detail"]["arrival_observed"],
        true
    );

    let mut scenario: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    for (outcome, finished) in [("interrupted", false), ("finished_no_arrival", true)] {
        scenario["home"]["channel"]["outcome"] = json!(outcome);
        fs::write(&state, scenario.to_string()).unwrap();
        let blocked = run();
        let detail = &blocked["steps"][2]["result"]["detail"];
        assert_eq!(blocked["completed"], false);
        assert_eq!(detail["outcome"], outcome);
        assert_eq!(detail["channel_finished"], finished);
        assert_eq!(detail["arrival_observed"], false);
        assert_eq!(blocked["final"]["position"]["map"], 1);
    }

    let mut stale: Value = serde_json::from_slice(&fs::read(&script).unwrap()).unwrap();
    stale["actions"][1]["observed_revision"] = json!(7);
    fs::write(&script, stale.to_string()).unwrap();
    let rejected = run();
    assert_eq!(rejected["completed"], false);
    assert_eq!(rejected["steps"].as_array().unwrap().len(), 2);
    assert_eq!(
        rejected["steps"][1]["result"]["detail"]["code"],
        "stale_state"
    );
    assert_eq!(rejected["final"]["position"]["map"], 1);
}

#[test]
fn debug_action_runner_requires_explicit_offline_mode() {
    let fixture = Fixture::new();
    let output = fixture
        .cli()
        .args(["debug", "action-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_arguments");
}

#[test]
fn live_debug_action_requires_explicit_opt_in_before_connecting() {
    let fixture = Fixture::new();
    for args in [
        &["debug", "action-submit", "1", "--input", "ignored.json"][..],
        &[
            "debug",
            "action-submit",
            "1",
            "--execute",
            "--offline",
            "--input",
            "ignored.json",
        ][..],
        &["bot", "pause", "1", "--execute"][..],
    ] {
        let result = fixture.cli().args(args).output().unwrap();
        assert_eq!(result.status.code(), Some(2));
        let error: Value = serde_json::from_slice(&result.stderr).unwrap();
        assert_eq!(error["error"]["code"], "invalid_arguments");
    }
}

#[cfg(unix)]
#[test]
fn live_debug_cli_treats_queue_ack_as_distinct_from_worker_result() {
    mock_live_debug_send(
        json!({"type":"cast_self","spell":41}),
        "cast_finished_observed",
    );
}

#[cfg(unix)]
#[test]
fn live_debug_cli_sends_new_typed_actions_through_the_existing_socket() {
    mock_live_debug_send_mode(json!({"type":"fish"}), "cast_finished_observed", true);
    mock_live_debug_send(
        json!({"type":"craft","recipe":2330}),
        "craft_finished_observed",
    );
    mock_live_debug_send(json!({"type":"pet_follow","pet":2}), "transport_accepted");
    mock_live_debug_send_mode(
        json!({
            "type":"process_profession_item","operation":"milling","item":2447,
            "item_guid":21,"backpack_slot":23,"stack_count":5
        }),
        "processing_finished_observed",
        true,
    );
    mock_live_debug_send_mode(
        json!({
            "type":"enchant_equipment","spell":7418,"item_guid":21,"expected_current_enchant":0
        }),
        "enchant_finished_observed",
        true,
    );
    mock_live_debug_send_mode(
        json!({
            "type":"vendor_buy","vendor":2,"item":42,"slot":3,"lots":1,"max_total_copper":30
        }),
        "vendor_delta_observed",
        true,
    );
    mock_live_debug_send_mode(
        json!({"type":"vendor_list","vendor":2}),
        "vendor_quote_observed",
        true,
    );
    mock_live_debug_send_mode(
        json!({
            "type":"vendor_sell","vendor":2,"item":42,"item_guid":9,"count":2,"min_total_copper":10
        }),
        "vendor_delta_observed",
        true,
    );
}

#[cfg(unix)]
#[test]
fn live_debug_cli_sends_typed_profession_missions() {
    mock_live_debug_send(
        json!({"type":"gather_profession", "profession":"mining", "resource":"Copper Vein"}),
        "mission_installed",
    );
    mock_live_debug_send(
        json!({"type":"level_profession", "recipe":2330, "target_rank":30, "max_crafts":12, "max_material_copper":18}),
        "mission_installed",
    );
}

#[cfg(unix)]
fn mock_live_debug_send(expected: Value, terminal_status: &'static str) {
    mock_live_debug_send_mode(expected, terminal_status, false);
}

#[cfg(unix)]
fn mock_live_debug_send_mode(expected: Value, terminal_status: &'static str, inline: bool) {
    mock_live_debug_send_args(expected, terminal_status, inline, None, "1");
}

#[cfg(unix)]
#[test]
fn debug_control_aliases_preserve_selector_and_typed_action() {
    for (argv, selector, action, status) in [
        (
            &["--execute", "debug", "emote", "tester", "wave", "--json"][..],
            "tester",
            json!({"type":"emote","emote":"wave"}),
            "transport_accepted",
        ),
        (
            &["debug", "hold", "1", "--execute", "15", "--json"][..],
            "1",
            json!({"type":"hold","seconds":15}),
            "hold_armed",
        ),
        (
            &["--lane", "1", "debug", "sit", "--execute", "--json"][..],
            "1",
            json!({"type":"posture","posture":"sit"}),
            "transport_accepted",
        ),
        (
            &["debug", "stand", "--bot", "tester", "--execute", "--json"][..],
            "tester",
            json!({"type":"posture","posture":"stand"}),
            "transport_accepted",
        ),
        (
            &[
                "debug",
                "replan-route",
                "1",
                "--lane",
                "1",
                "--execute",
                "--json",
            ][..],
            "1",
            json!({"type":"replan_route"}),
            "replan_requested",
        ),
    ] {
        mock_live_debug_send_args(action, status, true, Some(argv), selector);
    }
}

#[test]
fn conflicting_debug_selectors_and_missing_execution_fail_before_connecting() {
    let fixture = Fixture::new();
    for (i, argv) in [
        &["debug", "hold", "1", "10", "--lane", "2", "--execute"][..],
        &["--bot", "one", "debug", "emote", "two", "wave", "--execute"][..],
        &["debug", "sit", "--lane", "1", "--bot", "two", "--execute"][..],
        &[
            "debug",
            "action-submit",
            "one",
            "--bot",
            "two",
            "--execute",
            "--action-json",
            r#"{"type":"fish"}"#,
        ][..],
        &["debug", "stand", "--lane", "1"][..],
        &[
            "debug",
            "replan-route",
            "1",
            "--execute",
            "--input",
            "unused",
        ][..],
    ]
    .into_iter()
    .enumerate()
    {
        let output = fixture.cli().args(argv).output().unwrap();
        assert_eq!(
            output.status.code(),
            Some(2),
            "argv={argv:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stdout.is_empty());
        if i < 4 {
            let error: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["error"]["code"], "conflicting_selectors");
        }
    }
}

#[test]
fn connection_status_accepts_only_numeric_lane_and_agreeing_selector_sources() {
    let fixture = Fixture::new();
    let path = wow_infra::logging::structured::connection_path(&fixture.0.join("state"), LaneId(7));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({"format_version":1,"lane":7,"run_id":"synthetic","unix_ms":1}).to_string(),
    )
    .unwrap();
    for argv in [
        &["connection", "status", "7", "--offline", "--json"][..],
        &["--lane", "7", "connection", "status", "--offline", "--json"][..],
        &[
            "connection",
            "status",
            "7",
            "--lane",
            "7",
            "--offline",
            "--json",
        ][..],
    ] {
        let result = success(fixture.cli().args(argv).output().unwrap());
        assert_eq!(result["lane"], 7);
        assert!(result["ready_for_player_commands"].is_null());
    }
    for argv in [
        &["connection", "status", "7", "--lane", "8", "--offline"][..],
        &["connection", "status", "tester", "--offline"][..],
        &["connection", "status", "--bot", "7", "--offline"][..],
    ] {
        let output = fixture.cli().args(argv).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "argv={argv:?}");
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn semantic_positionals_are_not_lane_selectors() {
    let fixture = Fixture::new();
    for op in ["chain", "prereqs", "prerequisites"] {
        let result = success(
            fixture
                .cli()
                .args(["quest", op, "81", "--lane", "7", "--json"])
                .output()
                .unwrap(),
        );
        assert_eq!(result["quest"], 81);
    }
    let result = success(
        fixture
            .cli()
            .args(["craft", "recipes", "2330", "--lane", "7", "--json"])
            .output()
            .unwrap(),
    );
    assert!(
        result["recipes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|recipe| recipe["spell"] == 2330)
    );
    let result = success(
        fixture
            .cli()
            .args(["schema", "debug.action_submit", "--lane", "7", "--json"])
            .output()
            .unwrap(),
    );
    assert!(result["actions"]["hold"].is_array());
}

#[cfg(unix)]
#[test]
fn operator_wait_expiry_reports_unknown_without_replaying_action() {
    mock_live_debug_send_mode(json!({"type":"fish"}), "pending", true);
}

#[cfg(unix)]
fn mock_live_debug_send_args(
    expected: Value,
    terminal_status: &'static str,
    inline: bool,
    argv: Option<&[&str]>,
    selector: &str,
) {
    use std::{
        io::{Read, Write},
        os::unix::{fs::DirBuilderExt, net::UnixListener},
    };
    let marker = Fixture::new();
    let base = if Path::new("/private/tmp").exists() {
        PathBuf::from("/private/tmp")
    } else {
        fs::canonicalize("/tmp").unwrap()
    };
    let home = Fixture(
        base.join(marker.0.file_name().unwrap())
            .with_extension("debug-sock"),
    );
    let dir = home.0.join("state/operator");
    fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&dir)
        .unwrap();
    let listener = UnixListener::bind(dir.join("ctl")).unwrap();
    let path = home.0.join("proposal.json");
    let inline_json = expected.to_string();
    if !inline {
        fs::write(&path, &inline_json).unwrap();
    }
    let log = diagnostic_path(
        &home.0.join("logs"),
        DiagnosticStream::Transition,
        LaneId(1),
    );
    let snapshot =
        wow_infra::logging::structured::diagnostic_snapshot_path(&home.0.join("logs"), LaneId(1));
    fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
    fs::write(&snapshot,json!({
        "format_version":1,"lane":1,"run_id":"synthetic","worker":3,
        "unix_ms":wow_domain::time::Millis::wall_clock_now().0,"authenticated":true,"in_world":true
    }).to_string()).unwrap();
    let selector = selector.to_owned();
    let controller = std::thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let mut input = String::new();
        sock.read_to_string(&mut input).unwrap();
        let call = serde_json::from_str::<Value>(&input).unwrap();
        assert_eq!(call["operation"], "status");
        assert_eq!(call["selector"], selector);
        let status = json!({"version":1,"lane":1,"run_id":"synthetic","debug_actions_enabled":true,"debug_receipts":terminal_status == "pending"});
        sock.write_all(status.to_string().as_bytes()).unwrap();
        drop(sock);
        let (mut sock, _) = listener.accept().unwrap();
        input.clear();
        sock.read_to_string(&mut input).unwrap();
        let call: Value = serde_json::from_str(&input).unwrap();
        assert_eq!(call["selector"], selector);
        let action = &call["operation"]["debug_action"];
        assert_eq!(action["action"], expected);
        assert_eq!(action["expected_run_id"], "synthetic");
        assert_eq!(action["expected_worker"], 3);
        let id = action["request_id"].as_u64().unwrap();
        assert_eq!(
            action["expires_unix_ms"].as_u64(),
            Some((id >> 22) + wow_domain::DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS)
        );
        if terminal_status == "pending" {
            let reply = json!({"version":1,"queued":true,"applied":null,"lane":1,"request_id":id,"run_id":"synthetic"});
            sock.write_all(reply.to_string().as_bytes()).unwrap();
            drop(sock);
            let (mut sock, _) = listener.accept().unwrap();
            input.clear();
            sock.read_to_string(&mut input).unwrap();
            let call: Value = serde_json::from_str(&input).unwrap();
            assert_eq!(call["operation"]["action_status"]["request_id"], id);
            let reply = json!({"version":1,"receipt":{"run_id":"synthetic","request_id":id,"terminal":false,"phase":"dispatched"}});
            sock.write_all(reply.to_string().as_bytes()).unwrap();
            return;
        }
        let logger = DiagnosticLogger::new(
            "synthetic",
            [(DiagnosticStream::Transition, LaneId(1), log)],
        );
        logger.record(
            DiagnosticStream::Transition,
            LaneId(1),
            "debug_action_status",
            json!({"request_id":id,"status":"submitted","terminal":false}),
        );
        logger.record(
            DiagnosticStream::Transition,
            LaneId(1),
            "debug_action_status",
            json!({"request_id":id,"status":terminal_status,"terminal":true}),
        );
        logger.flush();
        let reply = json!({"version":1,"queued":true,"applied":false,"lane":1,"request_id":id,"run_id":"synthetic"});
        sock.write_all(reply.to_string().as_bytes()).unwrap();
        drop(sock);
    });
    let mut cli = home.cli();
    if let Some(argv) = argv {
        cli.args(argv);
    } else {
        cli.args(["debug", "action-submit", "1", "--execute"]);
        if inline {
            cli.args(["--action-json", &inline_json]);
        } else {
            cli.arg("--input").arg(&path);
        }
    }
    cli.args(["--timeout", "1"]);
    let actual = success(cli.output().unwrap());
    controller.join().unwrap();
    if terminal_status == "pending" {
        assert_eq!(actual["outcome"], "unknown");
        assert_eq!(actual["reason"], "result_timeout");
        assert!(actual["request_id"].is_u64());
    } else {
        assert_eq!(actual["outcome"], "worker_reported");
        assert_eq!(actual["result"]["status"], terminal_status);
    }
}

#[test]
fn restoration_snapshot_queries_use_worker_evidence_without_connecting() {
    use wow_infra::logging::structured::diagnostic_snapshot_path;

    let fixture = Fixture::new();
    let path = diagnostic_snapshot_path(&fixture.0.join("logs"), LaneId(7));
    fs::create_dir_all(path.parent().unwrap()).unwrap();

    let active = json!([{"quest":287,"complete":false,"objectives":[2, 0]}]);
    let search = json!({"objective":287,"radius_yards":25,"exhausted":false});
    let blockers = json!([{"code":"route_unavailable"}]);
    let snapshot = json!({
        "format_version":1,"run_id":"fixture-run","lane":7,"unix_ms":1,
        "quest":{"active":active,"search":search,"blockers":blockers},
        "memory":{"scope":"session","remembered_class_trainers":4,"remembered_bankers":0,
            "raw_text":"never_serialize_this"}
    });
    fs::write(&path, snapshot.to_string()).unwrap();

    for (group, op, data) in [
        ("quest", "search", search),
        ("quest", "objectives", active),
        ("quest", "blockers", blockers),
        (
            "memory",
            "inspect",
            json!({"scope":"session","remembered_class_trainers":4,"remembered_bankers":0}),
        ),
    ] {
        let response = success(
            fixture
                .cli()
                .args([group, op, "--lane", "7", "--offline", "--json"])
                .output()
                .unwrap(),
        );
        assert_eq!(response["lane"], 7);
        assert_eq!(response["run_id"], "fixture-run");
        assert_eq!(response["stale"], true);
        assert_eq!(response["offline"], true);
        assert_eq!(response["evidence"], "recorded");
        assert_eq!(response["data"], data);
    }

    let wrong_run = fixture
        .cli()
        .args([
            "quest",
            "search",
            "--lane",
            "7",
            "--run",
            "different",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(!wrong_run.status.success());
    assert!(String::from_utf8_lossy(&wrong_run.stderr).contains("snapshot_unavailable"));
}

#[test]
fn restoration_snapshot_queries_distinguish_no_evidence_from_no_blockers() {
    use wow_infra::logging::structured::diagnostic_snapshot_path;

    let fixture = Fixture::new();
    let path = diagnostic_snapshot_path(&fixture.0.join("logs"), LaneId(7));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut snapshot = json!({
        "format_version":1,"run_id":"fixture-run","lane":7,"unix_ms":1,
        "quest":{"active":[]},
        "memory":{"scope":"session","remembered_class_trainers":"not a count","raw_text":"private"}
    });
    fs::write(&path, snapshot.to_string()).unwrap();

    let query = |group: &str, op: &str| {
        success(
            fixture
                .cli()
                .args([group, op, "--lane", "7", "--offline", "--json"])
                .output()
                .unwrap(),
        )
    };
    for (group, op) in [
        ("quest", "blockers"),
        ("quest", "search"),
        ("memory", "inspect"),
    ] {
        let response = query(group, op);
        assert_eq!(response["evidence"], "not_recorded");
        assert!(response["data"].is_null());
    }
    let objectives = query("quest", "objectives");
    assert_eq!(objectives["evidence"], "recorded");
    assert_eq!(objectives["data"], json!([]));

    snapshot["quest"]["blockers"] = json!([]);
    fs::write(&path, snapshot.to_string()).unwrap();
    let blockers = query("quest", "blockers");
    assert_eq!(blockers["evidence"], "recorded");
    assert_eq!(blockers["data"], json!([]));
}

#[test]
fn restoration_capabilities_distinguish_inspection_from_unsupported_operations() {
    let fixture = Fixture::new();
    let response = success(
        fixture
            .cli()
            .args(["--lane", "7", "capabilities", "--json"])
            .output()
            .unwrap(),
    );
    let views = response["snapshot_diagnostics"].as_array().unwrap();
    for view in [
        "quest search",
        "quest objectives",
        "quest blockers",
        "memory inspect",
    ] {
        assert!(views.contains(&json!(view)));
    }
    let unsupported = response["not_supported"].as_array().unwrap();
    for capability in [
        "bulk goal submission",
        "arbitrary goal replanning",
        "raw memory store inspection",
    ] {
        assert!(unsupported.contains(&json!(capability)));
    }
}

#[test]
fn capabilities_do_not_claim_a_live_model_provider_for_the_deterministic_worker() {
    let fixture = Fixture::new();
    let response = success(
        fixture
            .cli()
            .args(["capabilities", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        response["model_execution"],
        json!({"worker_policy":"deterministic","live_provider":false})
    );
    assert_eq!(response["offline_model_action_preview"], true);
    assert_eq!(response["offline_model_action_runner"], true);
}

#[test]
fn debug_action_schema_lists_typed_cast_and_recall_not_automatic_actions() {
    let fixture = Fixture::new();
    let response = success(
        fixture
            .cli()
            .args(["schema", "debug.action_submit", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(response["actions"]["fish"], json!([]));
    assert_eq!(response["actions"]["craft"], json!(["recipe"]));
    assert_eq!(response["actions"]["pet_follow"], json!(["pet"]));
    for operation in [
        "raw",
        "self_resurrect",
        "use_fishing_bobber",
        "explore_frostmane_hold",
    ] {
        assert!(response["actions"].get(operation).is_none());
    }
}

#[test]
fn memory_inspect_only_exposes_scoped_reconnect_counters() {
    let fixture = Fixture::new();
    let path = wow_infra::logging::structured::diagnostic_snapshot_path(
        &fixture.0.join("logs"),
        LaneId(7),
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        json!({
            "format_version":1,"run_id":"fixture-run","lane":7,"unix_ms":1,
            "memory":{
                "scope":"session", "reconnect_scope":"same_worker_same_character",
                "death_risk_count":2, "character_guid":12345,
                "death_risk_entries":[{"ignored":"sensitive"}]
            }
        })
        .to_string(),
    )
    .unwrap();
    let response = success(
        fixture
            .cli()
            .args(["memory", "inspect", "--lane", "7", "--offline", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        response["data"],
        json!({
            "scope":"session", "reconnect_scope":"same_worker_same_character", "death_risk_count":2
        })
    );
}

#[test]
fn crafting_recipe_lookup_is_offline_reviewed_data() {
    let fixture = Fixture::new();
    let result = success(
        fixture
            .cli()
            .args(["craft", "recipes", "2330", "--offline", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(result["source"], "stock_catalog");
    assert_eq!(result["recipes"][0]["name"], "Minor Healing Potion");
    assert_eq!(
        result["recipes"][0]["reagents"],
        json!([[2447, 1], [765, 1], [3371, 1]])
    );
}

#[test]
fn profession_view_reports_snapshot_evidence_offline_without_changing_skills_view() {
    use wow_infra::logging::structured::diagnostic_snapshot_path;

    let fixture = Fixture::new();
    let path = diagnostic_snapshot_path(&fixture.0.join("logs"), LaneId(7));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let skills = json!({"755":[1,75]});
    let professions = json!({
        "observed":true,"trained":[{"name":"jewelcrafting","skill":755,"rank":1,"max":75}],
        "auto_training_enabled":true,"primary_selection":["jewelcrafting","mining"],
        "opportunistic_first_aid":false
    });
    fs::write(
        &path,
        json!({"format_version":1,"run_id":"fixture-run","lane":7,"unix_ms":1,
        "character":{"skills":skills,"professions":professions}})
        .to_string(),
    )
    .unwrap();

    for (op, expected) in [("professions", professions), ("skills", skills)] {
        let result = success(
            fixture
                .cli()
                .args(["character", op, "--lane", "7", "--offline", "--json"])
                .output()
                .unwrap(),
        );
        assert_eq!(result["run_id"], "fixture-run");
        assert_eq!(result["stale"], true);
        assert_eq!(result["data"], expected);
    }
}

#[test]
fn debug_cli_rejects_ambiguous_or_invalid_inline_json_before_connecting() {
    let fixture = Fixture::new();
    let invalid = [
        (
            &["--input", "unused", "--action-json", "{\"type\":\"fish\"}"][..],
            "invalid_arguments",
        ),
        (
            &[
                "--action-json",
                "{\"type\":\"craft\",\"recipe\":2330,\"recipe\":1}",
            ][..],
            "invalid_debug_action",
        ),
        (
            &["--action-json", "{\"type\":\"raw\"}"][..],
            "invalid_debug_action",
        ),
    ];
    for (args, expected) in invalid {
        let output = fixture
            .cli()
            .args(["debug", "action-submit", "1", "--execute"])
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let reply: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(reply["error"]["code"], expected);
    }
}

#[test]
fn navigation_export_does_not_draw_rejected_steps_or_join_movement_ids() {
    let fixture = Fixture::new();
    let path = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Navigation,
        LaneId(7),
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let record = |sequence: u64, kind: &str, movement_id: u64, x: f64| {
        json!({"format_version":1,"lane":7,"run_id":"offline-fixture",
            "unix_ms":sequence,"sequence":sequence,"record_type":kind,"movement_id":movement_id,
            "from":{"x":x-1.0,"y":0.0,"z":0.0},"to":{"x":x,"y":0.0,"z":0.0}})
    };
    let rows = [
        record(1, "movement_step_selected", 11, 1.0),
        record(2, "movement_step_rejected", 11, 9000.0),
        record(3, "movement_step_selected", 11, 2.0),
        record(4, "movement_step_selected", 12, 51.0),
    ];
    fs::write(
        &path,
        rows.iter()
            .map(|value| format!("{value}\n"))
            .collect::<String>(),
    )
    .unwrap();
    for format in ["json", "geojson", "svg"] {
        let output = fixture.0.join(format!("navigation.{format}"));
        let report = success(
            fixture
                .cli()
                .args([
                    "navigation",
                    "export",
                    "--offline",
                    "--lane",
                    "7",
                    "--format",
                    format,
                    "--output",
                    output.to_str().unwrap(),
                    "--json",
                ])
                .output()
                .unwrap(),
        );
        assert_eq!(report["selected_steps"], 3);
        assert_eq!(report["segments"], 2);
        let data = fs::read_to_string(output).unwrap();
        assert!(!data.contains("9000.0"));
        match format {
            "json" => {
                let parsed: serde_json::Value = serde_json::from_str(&data).unwrap();
                assert_eq!(parsed["segments"][0]["movement_id"], 11);
                assert_eq!(parsed["segments"][0]["points"].as_array().unwrap().len(), 3);
                assert_eq!(parsed["segments"][1]["movement_id"], 12);
                assert_eq!(parsed["segments"][1]["points"].as_array().unwrap().len(), 2);
            }
            "geojson" => {
                let parsed: serde_json::Value = serde_json::from_str(&data).unwrap();
                assert_eq!(parsed["type"], "FeatureCollection");
                assert_eq!(parsed["features"].as_array().unwrap().len(), 2);
                assert_eq!(
                    parsed["features"][0]["geometry"]["coordinates"],
                    json!([[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]])
                );
            }
            _ => assert_eq!(data.matches("<polyline").count(), 2),
        }
    }
}

#[test]
fn capture_duration_reads_final_records_and_preserves_bundle_projection() {
    use std::io::Write;
    let fixture = Fixture::new();
    let log = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Navigation,
        LaneId(7),
    );
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .append(true)
        .open(log)
        .unwrap();
    let mut write = |seq| {
        writeln!(
            file,
            "{}",
            json!({
                "format_version":1,"lane":7,"run_id":"capture-fixture",
                "record_type":"movement_step_selected","unix_ms":seq,"sequence":seq,
                "to":{"x":1,"y":2,"z":3},"raw_text":"not shareable"
            })
        )
        .unwrap();
        file.flush().unwrap();
    };
    write(1);
    let output = fixture.0.join("capture-bundle");
    let child = fixture
        .cli()
        .args([
            "debug",
            "capture",
            "--offline",
            "--lane",
            "7",
            "--run",
            "capture-fixture",
            "--duration",
            "1",
            "--poll-ms",
            "500",
            "--output",
            output.to_str().unwrap(),
            "--json",
        ])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(750));
    write(2);
    let report = success(child.wait_with_output().unwrap());
    assert_eq!(report["records"], 2);
    assert_eq!(report["capture_performance"]["snapshot_reads"], 0);
    assert_eq!(report["capture_performance"]["event_size_measurements"], 2);
    let projected = fs::read_to_string(output.join("events.jsonl")).unwrap();
    assert_eq!(projected.lines().count(), 2);
    assert!(!projected.contains("not shareable"));
    assert!(!projected.contains("\"to\""));
}

#[test]
fn quest_work_views_replay_only_attributed_observed_selections() {
    let fixture = Fixture::new();
    let path = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Transition,
        LaneId(7),
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let event = |seq: u64, ty: &str, quest: Option<u32>, kind: &str| {
        json!({
            "format_version":1,"run_id":"quest-fixture","lane":7,"unix_ms":seq,
            "sequence":seq,"record_type":ty,"quest":quest,"kind":kind,
            "reason":"synthetic","estimated_walk_yards":8.0
        })
    };
    let mut objective = event(1, "quest_work_selected", Some(81), "objective");
    objective["alternatives"] =
        json!([{"quest":93,"kind":"turn_in","reason":"unverified_destination"}]);
    let rows = [
        objective,
        event(2, "quest_work_selected", Some(91), "turn_in"),
        event(3, "quest_turn_in_result", None, ""),
        event(4, "quest_turn_in_result", Some(91), ""),
    ];
    fs::write(
        &path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    let view = |args: &[&str]| {
        success(
            fixture
                .cli()
                .arg("quest")
                .args(args)
                .args([
                    "--offline",
                    "--lane",
                    "7",
                    "--run",
                    "quest-fixture",
                    "--json",
                ])
                .output()
                .unwrap(),
        )
    };
    assert_eq!(view(&["priorities"])["data"].as_array().unwrap().len(), 2);
    assert_eq!(view(&["plan"])["data"]["quest"], 91);
    let outcomes = view(&["turn-ins"]);
    assert_eq!(outcomes["data"].as_array().unwrap().len(), 2);
    assert_eq!(outcomes["unattributed_records"], 1);
    assert_eq!(
        view(&["explain", "81"])["data"].as_array().unwrap().len(),
        1
    );
    assert_eq!(
        view(&["explain", "93"])["data"][0]["alternatives"][0]["reason"],
        "unverified_destination"
    );
    assert_eq!(view(&["explain", "999"])["evidence"], "not_observed");
    let output = fixture.0.join("shareable");
    success(
        fixture
            .cli()
            .args([
                "debug",
                "bundle",
                "--offline",
                "--lane",
                "7",
                "--run",
                "quest-fixture",
                "--output",
                output.to_str().unwrap(),
                "--json",
            ])
            .output()
            .unwrap(),
    );
    let exported = fs::read_to_string(output.join("events.jsonl")).unwrap();
    assert!(exported.contains("quest_work_selected"));
    assert!(!exported.contains("estimated_walk_yards"));
    assert!(!exported.contains("synthetic"));
}

#[test]
fn operational_evidence_is_scoped_and_bundle_stays_metadata_only() {
    let fixture = Fixture::new();
    let event = |seq: u64, kind: &str, data: serde_json::Value| {
        let mut record = json!({"format_version":1,"lane":7,"run_id":"evidence-fixture",
            "unix_ms":seq,"sequence":seq,"record_type":kind});
        record
            .as_object_mut()
            .unwrap()
            .extend(data.as_object().unwrap().clone());
        record.to_string() + "\n"
    };
    let transition = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Transition,
        LaneId(7),
    );
    let navigation = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Navigation,
        LaneId(7),
    );
    for path in [&transition, &navigation] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    fs::write(transition, [
        event(1, "facing_request", json!({"facing_action_id":17,"blocked_action_id":16})),
        event(2, "facing_terminal", json!({"facing_action_id":17,"blocked_action_id":16,
            "outcome":"observed","elapsed_ms":25,"orientation_samples":{"total":3,"raw_location":"secret"}})),
        event(3, "action_decision", json!({"facing_action_id":17,"action_id":19,"result":"Sent"})),
        event(4, "scheduler_deadline_observed", json!({"gate":"facing","overshoot_ms":5,"wake_source":"mission_tick"})),
        event(5, "scheduler_deadline_observed", json!({"gate":"facing","overshoot_ms":9})),
    ].concat()).unwrap();
    fs::write(
        navigation,
        [
            event(
                1,
                "movement_step_rejected",
                json!({"movement_id":81,"reason":"no_route","destination":{"x":123}}),
            ),
            event(2, "movement_route_installed", json!({"movement_id":82})),
        ]
        .concat(),
    )
    .unwrap();
    let read = |args: &[&str]| {
        success(
            fixture
                .cli()
                .args(args)
                .args([
                    "--offline",
                    "--lane",
                    "7",
                    "--run",
                    "evidence-fixture",
                    "--json",
                ])
                .output()
                .unwrap(),
        )
    };
    let facing = read(&["facing", "explain", "16"]);
    assert_eq!(facing["data"].as_array().unwrap().len(), 2);
    assert_eq!(facing["data"][1]["orientation_samples"], json!({"total":3}));
    assert_eq!(
        read(&["facing", "explain", "17"])["data"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        read(&["facing", "summary"])["data"]["counts"]["facing_confirmations"],
        1
    );
    assert_eq!(
        read(&["scheduler", "deadlines"])["data"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        read(&["scheduler", "latency"])["data"]["facing"]["p95_ms"],
        9
    );
    assert_eq!(
        read(&["navigation", "failures"])["data"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let nav = read(&["navigation", "explain", "81"]);
    assert_eq!(nav["data"][0]["movement_id"], 81);
    assert!(nav["data"][0].get("destination").is_none());
    assert_eq!(
        read(&["navigation", "explain", "99"])["evidence"],
        "not_observed"
    );
    let output = fixture.0.join("bundle");
    read(&["debug", "bundle", "--output", output.to_str().unwrap()]);
    let bundle = fs::read_to_string(output.join("events.jsonl")).unwrap();
    assert!(bundle.contains("scheduler_deadline_observed"));
    assert!(!bundle.contains("orientation_samples"));
    assert!(!bundle.contains("overshoot_ms"));
    assert!(!bundle.contains("destination"));
}

#[test]
fn diagnosis_compares_isolated_runs_and_preserves_missing_evidence() {
    let old = Fixture::new();
    let new = Fixture::new();
    for (fixture, run) in [(&old, "old"), (&new, "new")] {
        let path = diagnostic_path(
            &fixture.0.join("logs"),
            DiagnosticStream::Transition,
            LaneId(7),
        );
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut rows = String::new();
        for (i, kind) in [
            "facing_request",
            "facing_terminal",
            "scheduler_deadline_observed",
        ]
        .into_iter()
        .enumerate()
        {
            if run == "old" && i == 2 {
                break;
            }
            let mut row = json!({"lane":7,"format_version":1,"record_type":kind,"run_id":run,"sequence":i+1,"unix_ms":i+1,"facing_action_id":3,"outcome":"timeout_fallback","elapsed_ms":1001,"gate":"facing","overshoot_ms":1,"private":"secret"});
            if run == "new" {
                row["orientation_evidence"] = json!("unchanged_orientation");
            }
            rows.push_str(&format!("{row}\n"));
        }
        // Keep early facing evidence even when state updates exceed the normal tail.
        if run == "new" {
            for seq in 4..40 {
                let update = json!({"lane":7,"format_version":1,"record_type":"authoritative_state_changed",
                    "run_id":run,"sequence":seq,"unix_ms":seq,"padding":"x".repeat(65_536)});
                rows.push_str(&format!("{update}\n"));
            }
        }
        fs::write(path, rows).unwrap();
    }
    let result = success(
        new.cli()
            .args(["--lane", "7", "compare", "--before-home"])
            .arg(&old.0)
            .args(["--before", "old", "--after", "new", "--json"])
            .output()
            .unwrap(),
    );
    assert!(result["before"]["scheduler"]["latency"].is_null());
    assert!(result["before"]["facing"]["orientation_evidence"].is_null());
    assert_eq!(
        result["after"]["facing"]["orientation_evidence"]["unchanged_orientation"],
        1
    );
    assert_eq!(
        result["after"]["scheduler"]["latency"]["facing"]["p95_ms"],
        1
    );
    assert_eq!(
        result["after_minus_before"]["/actions/counts/facing_timeouts"],
        0
    );
    assert!(result["after_minus_before"]["/scheduler/latency/facing/p95_ms"].is_null());
    assert!(!result.to_string().contains("secret"));
    for (run, ok) in [("new", true), ("old", false)] {
        let out = new
            .cli()
            .args(["--lane", "7", "diagnose", "--run", run, "--json"])
            .output()
            .unwrap();
        assert_eq!(out.status.success(), ok);
        if ok {
            assert_eq!(success(out)["facing"]["unmatched_requests"], 0);
        }
    }
}

#[test]
fn diagnosis_normalizes_retained_windows_and_does_not_invent_evidence() {
    let fixture = Fixture::new();
    let stream = |kind| diagnostic_path(&fixture.0.join("logs"), kind, LaneId(7));
    let transitions = stream(DiagnosticStream::Transition);
    let navigation = stream(DiagnosticStream::Navigation);
    for path in [&transitions, &navigation] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    let event = |run: &str, seq: u64, time: u64, kind: &str, fields: serde_json::Value| {
        let mut row = json!({"format_version":1,"run_id":run,"lane":7,"sequence":seq,"unix_ms":time,"record_type":kind});
        row.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        format!("{row}\n")
    };
    fs::write(
        &transitions,
        [
            event("old", 1, 1000, "run_started", json!({})),
            event(
                "old",
                2,
                31000,
                "mission_installed",
                json!({"mission_id":4}),
            ),
            event(
                "new",
                1,
                1000,
                "run_started",
                json!({"git_revision":"a".repeat(40),"diagnostic_schema_version":1}),
            ),
            event("new", 2, 1100, "mission_installed", json!({"mission_id":4})),
            event(
                "new",
                3,
                1200,
                "action_decision",
                json!({"mission_id":4,"action_id":7,"result":"Sent"}),
            ),
            event(
                "new",
                4,
                1300,
                "quest_work_selected",
                json!({"quest":91,"kind":"turn_in"}),
            ),
            event(
                "new",
                5,
                1500,
                "quest_turn_in_result",
                json!({"quest":91,"confirmed":true}),
            ),
            event(
                "new",
                6,
                61000,
                "action_decision",
                json!({"mission_id":4,"action_id":8,"result":"Rejected"}),
            ),
        ]
        .concat(),
    )
    .unwrap();
    let rejected = || json!({"work_id":3,"movement_id":8,"purpose":"Quest","reason":"NoRoute"});
    fs::write(
        navigation,
        [
            event(
                "new",
                1,
                1500,
                "movement_step_selected",
                json!({"movement_id":8}),
            ),
            event("new", 2, 1600, "movement_step_rejected", rejected()),
            event("new", 3, 1700, "movement_step_rejected", rejected()),
        ]
        .concat(),
    )
    .unwrap();
    let output = success(
        fixture
            .cli()
            .args([
                "--lane", "7", "compare", "--before", "old", "--after", "new", "--json",
            ])
            .output()
            .unwrap(),
    );
    assert!(output["before"]["navigation"]["selected_steps"].is_null());
    assert_eq!(output["before"]["action_lifecycle"]["decision_records"], 0);
    assert!(output["before"]["action_lifecycle"]["sent_percent"].is_null());
    assert_eq!(output["before"]["identity"]["evidence"], "not_observed");
    assert_eq!(output["after"]["identity"]["git_revision"], "a".repeat(40));
    assert_eq!(output["after"]["navigation"]["rejected_per_minute"], 2.0);
    assert_eq!(
        output["after"]["navigation"]["repeated_failure_groups"][0]["work_id"],
        3
    );
    assert_eq!(output["after"]["action_lifecycle"]["sent_percent"], 50.0);
    assert_eq!(
        output["after"]["mission_progress"]["installation_to_first_sent_action_ms"]["median_ms"],
        100
    );
    assert_eq!(
        output["after"]["mission_progress"]["turn_in_selection_to_confirmed_response_ms"]["p95_ms"],
        200
    );
    assert!(output["normalized_after_minus_before"]["/navigation/rejected_per_minute"].is_null());
    assert_eq!(
        output["normalized_after_minus_before"]["/action_lifecycle/sent_per_minute"],
        1.0
    );
}

#[test]
fn diagnosis_partitions_receipts_at_worker_start_and_keeps_partial_identity() {
    let fixture = Fixture::new();
    let streams = [DiagnosticStream::Network, DiagnosticStream::Transition];
    let event = |seq: u64, kind: &str, fields: serde_json::Value| {
        let mut row = json!({"format_version":1,"lane":7,"run_id":"receipt-fixture","sequence":seq,"unix_ms":seq,"record_type":kind});
        row.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        format!("{row}\n")
    };
    let network = [
        event(
            1,
            "action_transport_result",
            json!({"action_id":2,"accepted":true}),
        ),
        event(
            2,
            "run_started",
            json!({"process_id":11,"worker_generation":2,"git_revision":"a".repeat(64),"diagnostic_schema_version":1}),
        ),
        event(
            3,
            "action_transport_result",
            json!({"action_id":1,"accepted":true}),
        ),
        event(
            4,
            "action_transport_result",
            json!({"action_id":1,"accepted":true}),
        ),
        // The wall clock moved backwards after restart; file order still owns receipt IDs.
        event(5, "run_started", json!({"process_id":12,"worker_generation":3,"unix_ms":1})),
        event(
            6,
            "action_transport_result",
            json!({"action_id":1,"accepted":false}),
        ),
    ]
    .concat();
    let transitions = [
        event(
            1,
            "run_started",
            json!({"process_id":11,"worker_generation":2,"git_revision":"a".repeat(64),"diagnostic_schema_version":1}),
        ),
        event(
            2,
            "facing_terminal",
            json!({"outcome":"timeout_fallback","elapsed_ms":1001}),
        ),
        event(
            3,
            "facing_terminal",
            json!({"outcome":"observed","elapsed_ms":20}),
        ),
        event(
            4,
            "debug_action_status",
            json!({"request_id":7,"status":"vendor_quote_observed","terminal":true}),
        ),
        event(5, "action_decision", json!({"action_id":1,"result":"Sent"})),
        event(6, "run_started", json!({"process_id":12,"worker_generation":3})),
        event(
            7,
            "debug_action_status",
            json!({"request_id":7,"status":"cancelled","terminal":true}),
        ),
        event(8, "action_decision", json!({"action_id":1,"result":"Sent"})),
        event(9, "action_decision", json!({"action_id":2,"result":"Sent"})),
    ]
    .concat();
    for (stream, content) in streams.into_iter().zip([network, transitions]) {
        let path = diagnostic_path(&fixture.0.join("logs"), stream, LaneId(7));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    let report = success(
        fixture
            .cli()
            .args([
                "diagnose",
                "--offline",
                "--lane",
                "7",
                "--run",
                "receipt-fixture",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    assert_eq!(report["identity"]["evidence"], "partial");
    assert_eq!(report["identity"]["git_revisions"], json!(["a".repeat(64)]));
    assert_eq!(report["facing"]["terminal_sample_count"], 2);
    assert_eq!(report["facing"]["timeout_percent"], 50.0);
    assert_eq!(
        report["action_lifecycle"]["sent_transport_correlation"],
        json!({
            "scoped_sent_actions":3,"matching_acceptances":1,"matching_rejections":1,
            "conflicting_matches":0,"no_retained_receipt":1,
        })
    );
    assert_eq!(
        report["action_lifecycle"]["general_transport"]["sample_count"],
        2
    );
    assert_eq!(
        report["action_lifecycle"]["general_transport"]["accepted_percent"],
        50.0
    );
    assert_eq!(
        report["action_lifecycle"]["general_transport"]["unscoped_records"],
        1
    );
    assert_eq!(
        report["action_lifecycle"]["debug_receipts"]["terminal_status_counts"]["vendor_quote_observed"],
        1
    );
    assert_eq!(
        report["action_lifecycle"]["debug_receipts"]["terminal_status_counts"]["cancelled"],
        1
    );
}

#[test]
fn diagnosis_reports_only_retained_authoritative_milestone_ages() {
    let fixture = Fixture::new();
    let path = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Transition,
        LaneId(7),
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let row = |sequence, unix_ms, run, record_type, quest, credit_increased, became_complete| {
        json!({"format_version":1,"run_id":run,"lane":7,"sequence":sequence,
            "unix_ms":unix_ms,"record_type":record_type,"quest":quest,
            "credit_increased":credit_increased,"became_complete":became_complete})
    };
    let rows = [
        row(1, 1000, "run", "quest_list_confirmed", None, false, false),
        row(
            2,
            2000,
            "run",
            "quest_progress_confirmed",
            Some(380),
            true,
            false,
        ),
        row(
            3,
            3000,
            "run",
            "quest_progress_confirmed",
            Some(380),
            false,
            true,
        ),
        row(
            4,
            4000,
            "run",
            "quest_turn_in_result",
            Some(380),
            false,
            false,
        ),
        row(
            5,
            5000,
            "run",
            "quest_reward_confirmed",
            Some(380),
            false,
            false,
        ),
        row(6, 8000, "run", "scheduler_waiting", None, false, false),
        row(
            1,
            9000,
            "other",
            "quest_reward_confirmed",
            Some(3096),
            false,
            false,
        ),
    ];
    fs::write(
        path,
        rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
    )
    .unwrap();
    let report = success(
        fixture
            .cli()
            .args(["--lane", "7", "diagnose", "--run", "run", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(
        report["mission_progress"]["latest_milestones"],
        json!({
            "last_credit_increase":{"quest":380,"unix_ms":2000,"age_at_window_end_ms":6000},
            "last_became_complete":{"quest":380,"unix_ms":3000,"age_at_window_end_ms":5000},
            "last_reward":{"quest":380,"unix_ms":5000,"age_at_window_end_ms":3000,
                "evidence_kind":"authoritative_quest_completion","reward_item_receipt":"unverified"},
            "last_giver_response":{"quest":null,"unix_ms":1000,"age_at_window_end_ms":7000},
        })
    );
}

#[test]
fn survival_views_keep_missing_evidence_distinct_and_decisions_scoped() {
    use wow_infra::logging::structured::diagnostic_snapshot_path;
    let fixture = Fixture::new();
    let logs = fixture.0.join("logs");
    let snap = diagnostic_snapshot_path(&logs, LaneId(7));
    let transitions = diagnostic_path(&logs, DiagnosticStream::Transition, LaneId(7));
    fs::create_dir_all(snap.parent().unwrap()).unwrap();
    let read = |view: &str| {
        success(
            fixture
                .cli()
                .args([
                    "survival",
                    view,
                    "--offline",
                    "--lane",
                    "7",
                    "--run",
                    "fixture",
                    "--json",
                ])
                .output()
                .unwrap(),
        )
    };
    assert_eq!(read("status")["evidence"], "not_recorded");
    fs::write(
        &snap,
        json!({"lane":7,"run_id":"fixture","format_version":1,"unix_ms":1,
        "survival":{"band":"","decision":"","reason":"","attackers":[],"escape_routes":[]},
        "combat":{"pet":{"guid":null,"active":null}}})
        .to_string(),
    )
    .unwrap();
    assert!(read("threats")["data"].is_null());
    assert_eq!(read("pet")["evidence"], "not_recorded");
    fs::write(
        &snap,
        json!({"lane":7,"run_id":"fixture","format_version":1,"unix_ms":1,
        "survival":{"band":"weak","decision":"flee","reason":"outnumbered","attackers":[{"id":5}],
            "escape_routes":[{"x":1}],"player_recovery":{"active":false}},
        "combat":{"pet":{"active":false}},"death":{"phase":"alive"}})
        .to_string(),
    )
    .unwrap();
    let flee = read("flee");
    assert_eq!(flee["data"]["decision"], "flee");
    assert_eq!(
        flee["data"]["candidate_routes"].as_array().unwrap().len(),
        1
    );
    assert!(flee["safety_conclusion"].is_null());
    assert_eq!(read("pet")["data"]["active"], false);
    assert_eq!(read("recovery")["data"]["living"]["active"], false);

    let row = |seq, origin| {
        json!({"lane":7,"run_id":"fixture","format_version":1,
        "unix_ms":seq,"sequence":seq,"record_type":"action_decision",
        "origin":origin,"result":"Sent","other":"private"})
    };
    let reassessment = json!({"lane":7,"run_id":"fixture","format_version":1,
        "unix_ms":3,"sequence":3,"record_type":"combat_survival_decision",
        "mode":"flee","reason":"outnumbered","player":5,"companions":0,"other":"private"});
    fs::write(
        &transitions,
        format!(
            "{}\n{}\n{reassessment}\n",
            row(1, "Recovery"),
            row(2, "SystemPolicy")
        ),
    )
    .unwrap();
    let evidence = read("decisions");
    assert_eq!(evidence["data"].as_array().unwrap().len(), 2);
    assert_eq!(evidence["data"][0]["dispatch_result"], "Sent");
    assert_eq!(evidence["data"][1]["assessment"]["direct_attackers"], 5);
    assert_eq!(evidence["data"][1]["assessment"]["reason"], "outnumbered");
    assert!(!evidence.to_string().contains("private"));
}

#[test]
fn movement_watchdog_views_keep_retained_evidence_and_unavailable_distinct() {
    let fixture = Fixture::new();
    let write = |stream, records: &[(&str, serde_json::Value)]| {
        let path = diagnostic_path(&fixture.0.join("logs"), stream, LaneId(7));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lines: String = records
            .iter()
            .enumerate()
            .map(|(index, (kind, fields))| {
                let sequence = index + 1;
                let mut row = json!({"format_version":1,"lane":7,"run_id":"movement-fixture",
                "unix_ms":sequence,"sequence":sequence,"record_type":kind});
                row.as_object_mut()
                    .unwrap()
                    .extend(fields.as_object().unwrap().clone());
                row.to_string() + "\n"
            })
            .collect();
        fs::write(path, lines).unwrap();
    };
    write(
        DiagnosticStream::Navigation,
        &[
            (
                "movement_lifecycle",
                json!({"movement_id":17,"phase":"transport","action_id":99,
            "movement_epoch":3,"transport_accepted":true,"observed_after_dispatch":false,
            "dispatched_position":{"x":4,"y":5,"z":6,"other":"private"}}),
            ),
            (
                "movement_lifecycle",
                json!({"movement_id":17,"phase":"projected","revision":43,"source":"active_mover",
            "provenance":"bot_prediction","projected_after_dispatch":true,"observed_after_dispatch":false,
            "projected_position":{"map":1,"point":{"x":1,"y":3,"z":4}}}),
            ),
            (
                "movement_lifecycle",
                json!({"movement_id":17,"phase":"observed","revision":44,"source":"active_mover","provenance":"server",
            "observed_after_dispatch":true,
            "observed_position":{"map":1,"point":{"x":2,"y":3,"z":4}}}),
            ),
            (
                "movement_step_rejected",
                json!({"movement_id":17,"geometry":{"assessment":"floor_discontinuity",
            "probes":{"raw_location":"private"}, "ground_contact_failure":{"destination":{"x":99},
            "vertical_delta_yards":2.1}}}),
            ),
            (
                "movement_progress_stalled",
                json!({"movement_id":18,"reason":"no_new_authoritative_position"}),
            ),
            (
                "quest_search_detour_requested",
                json!({"movement_id":18,"destination":{"x":55}}),
            ),
        ],
    );
    write(
        DiagnosticStream::MovementHeartbeat,
        &[(
            "movement_progress",
            json!({"movement_id":17,"source":"active_mover","revision":44,"remaining":9.0}),
        )],
    );
    write(
        DiagnosticStream::Transition,
        &[
            (
                "quest_work_selected",
                json!({"quest":18,"alternatives":[{"quest":19,"ready":true,
            "reason":"unverified_destination","destination":{"x":55}}]}),
            ),
            (
                "progress_watchdog",
                json!({"activity":"movement","key":{"map":1,"cell":[7,8,9],"purpose":"search_area"},
            "attempts":3,"last_confirmed_progress_ms_ago":null,"repeated_failure":true}),
            ),
        ],
    );
    let read = |args: &[&str]| {
        success(
            fixture
                .cli()
                .args(args)
                .args([
                    "--offline",
                    "--lane",
                    "7",
                    "--run",
                    "movement-fixture",
                    "--json",
                ])
                .output()
                .unwrap(),
        )
    };
    let explain = read(&["movement", "explain", "17"]);
    let rows = explain["data"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert!(rows.iter().all(|row| row["movement_id"] == 17));
    assert_eq!(
        read(&["movement", "continuity"])["data"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
    let reconciliation = read(&["movement", "reconciliation"]);
    let receipt = reconciliation["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["phase"] == "transport")
        .unwrap();
    assert_eq!(receipt["transport_accepted"], true);
    assert_eq!(receipt["observed_after_dispatch"], false);
    assert_eq!(
        receipt["dispatched_position"],
        json!({"map":null,"x":4.0,"y":5.0,"z":6.0})
    );
    assert!(receipt["observed_position"].is_null());
    let projected = reconciliation["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["phase"] == "projected")
        .unwrap();
    assert_eq!(projected["provenance"], "bot_prediction");
    assert_eq!(projected["projected_after_dispatch"], true);
    assert_eq!(projected["observed_after_dispatch"], false);
    assert!(projected["observed_position"].is_null());
    assert_eq!(projected["projected_position"]["map"], 1);
    assert!(
        reconciliation["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["observed_position"]["map"] == 1)
    );

    assert_eq!(read(&["movement", "stalls"])["data"][0]["movement_id"], 18);
    let geometry = read(&["navigation", "surfaces"])["data"][0]["geometry"].clone();
    assert_eq!(geometry["assessment"], "floor_discontinuity");
    assert!(geometry.get("probes").is_none());
    assert!(
        geometry["ground_contact_failure"]
            .get("destination")
            .is_none()
    );
    let alternatives = read(&["navigation", "alternatives"]);
    assert_eq!(alternatives["data"].as_array().unwrap().len(), 2);
    assert!(!alternatives.to_string().contains("\"destination\":"));
    let watchdog = read(&["watchdog", "status"]);
    assert_eq!(
        watchdog["data"]["key"],
        json!({"map":1,"purpose":"search_area"})
    );
    assert_eq!(watchdog["data"]["attempts"], 3);
    assert!(watchdog["data"]["last_confirmed_progress_ms_ago"].is_null());
    assert_eq!(
        read(&["movement", "explain", "99"])["evidence"],
        "not_observed"
    );
    let absent = success(
        fixture
            .cli()
            .args([
                "movement",
                "stalls",
                "--offline",
                "--lane",
                "7",
                "--run",
                "other-run",
                "--json",
            ])
            .output()
            .unwrap(),
    );
    assert!(absent["data"].is_null());
}

#[test]
fn quest_intelligence_reports_only_retained_authoritative_evidence() {
    let fixture = Fixture::new();
    let path = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Transition,
        LaneId(7),
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let write = |schema: u64, acceptance: bool| {
        let mut records = vec![
            ("run_started", json!({"diagnostic_schema_version":schema})),
            (
                "quest_work_selected",
                json!({"quest":19,"kind":"objective","alternatives":[
                {"quest":20,"reason":"requirements_unmet","ready":true,"raw_location":"private"}]}),
            ),
        ];
        if acceptance {
            records.push((
                "quest_acceptance_confirmed",
                json!({"quest":20,"follow_up":null,
                "same_giver_after_reward":true}),
            ));
        }
        records.extend([
            (
                "quest_progress_confirmed",
                json!({"quest":20,"credit_increased":true,"became_complete":true}),
            ),
            (
                "quest_turn_in_result",
                json!({"quest":20,"confirmed":true,"wait_ms":500}),
            ),
            ("quest_list_confirmed", json!({"wait_ms":22})),
        ]);
        let lines: String = records
            .into_iter()
            .enumerate()
            .map(|(index, (kind, fields))| {
                let sequence = index + 1;
                let mut row = json!({"format_version":1,"lane":7,"run_id":"quest-report",
                "unix_ms":sequence*1000,"sequence":sequence,"record_type":kind});
                row.as_object_mut()
                    .unwrap()
                    .extend(fields.as_object().unwrap().clone());
                row.to_string() + "\n"
            })
            .collect();
        fs::write(&path, lines).unwrap();
    };
    let read = |args: &[&str]| {
        success(
            fixture
                .cli()
                .args([
                    "--offline",
                    "--lane",
                    "7",
                    "--run",
                    "quest-report",
                    "--json",
                ])
                .args(args)
                .output()
                .unwrap(),
        )
    };
    write(2, true);
    let report = read(&["progress", "report"]);
    assert_eq!(report["milestones"]["last_acceptance"]["records"], 1);
    assert_eq!(
        report["milestones"]["last_same_giver_after_reward_acceptance"]["records"],
        1
    );
    assert_eq!(
        report["milestones"]["last_credit_increase"]["latest"]["quest"],
        20
    );
    assert_eq!(report["age_since_meaningful_progress_ms"], 2000);
    assert_eq!(report["window"]["last_retained_quest_event_ms"], 6000);
    assert_eq!(report["durations"]["list_response_wait"]["median_ms"], 22);
    assert_eq!(report["durations"]["turn_in_step_wait"]["median_ms"], 500);
    assert!(report["milestones"]["last_reward"]["records"].is_null());
    assert!(report["counts"]["giver_timeouts"].is_null());
    assert!(report["durations"]["quest_acceptance_to_reward"].is_null());
    assert_eq!(read(&["quest", "report"]), report);
    let candidates = read(&["quest", "candidates"]);
    assert_eq!(candidates["data"]["selected"]["quest"], 19);
    assert_eq!(candidates["data"]["alternatives"][0]["quest"], 20);
    assert!(!candidates.to_string().contains("private"));
    for op in ["chain", "prerequisites", "prereqs"] {
        let unavailable = read(&["quest", op, "20"]);
        assert_eq!(unavailable["quest"], 20);
        assert_eq!(unavailable["evidence"], "unavailable");
        assert!(unavailable["data"].is_null());
    }
    assert_eq!(
        read(&["quest", "capabilities"])["supported"]["candidates"],
        "retained_selection_only"
    );

    write(2, false);
    assert_eq!(
        read(&["progress", "report"])["milestones"]["last_acceptance"]["records"],
        0
    );
    assert!(
        read(&["progress", "report", "--limit", "1"])["milestones"]["last_acceptance"]["records"]
            .is_null()
    );
    write(1, false);
    assert!(read(&["progress", "report"])["milestones"]["last_acceptance"]["records"].is_null());
}

#[test]
fn portable_movement_report_reads_saved_steps_without_a_supervisor() {
    let fixture = Fixture::new();
    let path = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Navigation,
        LaneId(1),
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let row = json!({"format_version":1,"lane":1,"run_id":"portable","unix_ms":1,
        "sequence":1,"record_type":"movement_step_selected","movement_id":3});
    fs::write(path, format!("{row}\r\n")).unwrap();
    let mut cmd = fixture.cli();
    if !cfg!(windows) {
        cmd.arg("--offline");
    }
    let report = success(
        cmd.args(["--lane", "1", "movement", "quality", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(report["data"]["selected_steps"], 1);
    let caps = success(
        fixture
            .cli()
            .args(["capabilities", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(caps["local_ipc"], cfg!(unix));
    assert_eq!(caps["controls"].as_array().unwrap().is_empty(), !cfg!(unix));
}

#[test]
fn equipment_views_distinguish_missing_evidence_from_rejected_gear() {
    let f = Fixture::new();
    let path =
        wow_infra::logging::structured::diagnostic_snapshot_path(&f.0.join("logs"), LaneId(7));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let row = json!({"item":49778,"weapon":true,"skill":55,"reason":"proficiency_unobserved"});
    fs::write(path,json!({"format_version":1,"unix_ms":1,"lane":7,"run_id":"gear",
        "equipment_policy":{"skills_known":false,"candidates":[row],"recovery":"no_confirmed_main_hand"}}).to_string()).unwrap();
    let view = |args: &[&str]| {
        success(
            f.cli()
                .args(["--offline", "--lane", "7", "--json", "equipment"])
                .args(args)
                .output()
                .unwrap(),
        )
    };
    assert_eq!(view(&["explain", "49778"])["data"], row);
    assert_eq!(view(&["explain", "99"])["evidence"], "not_recorded");
    for op in ["weapons", "candidates", "rejected"] {
        assert_eq!(view(&[op])["data"][0], row);
    }
    assert_eq!(view(&["proficiencies"])["data"]["known"], false);
    assert_eq!(view(&["recovery"])["data"], "no_confirmed_main_hand");
    assert_eq!(view(&["status"])["data"]["skills_known"], false);
    let log = diagnostic_path(&f.0.join("logs"), DiagnosticStream::Transition, LaneId(7));
    fs::write(log,json!({"format_version":1,"lane":7,"run_id":"gear","unix_ms":1,"sequence":1,"record_type":"equipment_observed","slots":{"15":101}}).to_string()+"\n").unwrap();
    assert_eq!(view(&["history"])["data"][0]["slots"]["15"], 101);
}

#[test]
fn chat_preview_uses_the_ingame_grammar_without_a_supervisor() {
    let root = Fixture::new();
    let commands = [
        ".bot on",
        ".bot off",
        ".bot auto",
        ".bot clear",
        ".bot status",
        ".bot help",
        ".bot quest",
        ".bot gather Copper Vein",
        ".bot grind Wolf",
        ".bot pvp bg",
        ".bot goal explore",
        ".bot party healer",
        ".bot raid tank",
        ".bot craft 2330",
        ".bot profession-level 2330 115 12",
        ".bot levelcraft 2330 115 12",
        ".log start npc-visibility",
        ".log mark npcs-missing",
        ".log status",
        ".log stop",
        ".log help",
    ];
    for text in commands {
        let out = success(
            root.cli()
                .args(["chat", "run", "1", text, "--dry-run", "--json"])
                .output()
                .unwrap(),
        );
        assert_eq!(out["recognized"], true, "{text}");
        assert_eq!(out["dispatched"], false, "{text}");
    }
    let out = success(
        root.cli()
            .args(["chat", "run", "1", ".bot forget", "--dry-run", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(out["requires_confirmation"], true);
    assert_eq!(
        root.cli()
            .args(["chat", "run", "1", ".bot forget"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        root.cli()
            .args(["chat", "run", "1", ".unban account nobody", "--dry-run"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        root.cli()
            .args(["chat", "run", "1", ".bot quest", "--dry-run", "--execute"])
            .output()
            .unwrap()
            .status
            .code(),
        Some(2)
    );
}

#[cfg(unix)]
#[test]
fn capture_cli_uses_the_private_operator_socket_for_each_operation() {
    use std::io::{Read, Write};
    use std::os::unix::{fs::PermissionsExt, net::UnixListener};
    let root = Fixture::new();
    let dir = root.0.join("state/operator");
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = UnixListener::bind(dir.join("ctl")).unwrap();
    let expected = [
        json!({"capture_start":{"label":"npc-visibility"}}),
        json!({"capture_mark":{"label":"npcs-missing"}}),
        json!("capture_status"),
        json!("capture_stop"),
        json!({"attended_chat":{"command":".bot gather Copper Vein","confirm_forget":false}}),
    ];
    let server = std::thread::spawn(move || {
        for operation in expected {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            stream.read_to_end(&mut request).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&request).unwrap(),
                json!({"version":1,"operation":operation,"selector":"1"})
            );
            stream
                .write_all(
                    br#"{"version":1,"lane":1,"outcome":"accepted","message":"synthetic receipt"}"#,
                )
                .unwrap();
        }
    });
    let commands: &[&[&str]] = &[
        &["log", "start", "1", "--label", "npc-visibility"],
        &["log", "mark", "1", "--label", "npcs-missing"],
        &["log", "status", "1"],
        &["log", "stop", "1"],
        &["chat", "run", "1", ".bot gather Copper Vein"],
    ];
    for command in commands {
        let out = success(root.cli().args(*command).arg("--json").output().unwrap());
        assert_eq!(out["message"], "synthetic receipt");
    }
    server.join().unwrap();
}

#[test]
fn combat_diagnostics_distinguish_retained_unknown_from_rejection() {
    use wow_infra::logging::structured::diagnostic_snapshot_path;
    let fixture = Fixture::new();
    let path = diagnostic_snapshot_path(&fixture.0.join("logs"), LaneId(7));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        &path,
        json!({
            "format_version":1, "lane":7, "run_id":"combat-fixture", "unix_ms":1,
            "character":{"class_id":1,"power":[200,1000]},
            "combat":{"rotation":{"selected":{"spell":284,"rank":2},
                "decision_reason":"priority_selected","candidates":[
                {"spell":78,"status":"rejected","reason":"ability_requires_weapon"},
                {"spell":100,"status":"unknown"}
            ]},"pending_action":{"spell":78,"status":"dispatched"}}
        })
        .to_string(),
    )
    .unwrap();
    let args = ["combat", "rejected", "--lane", "7", "--offline"];
    let report = success(fixture.cli().args(args).arg("--json").output().unwrap());
    assert_eq!(report["evidence"], "recorded");
    assert_eq!(report["stale"], true);
    assert_eq!(
        report["data"],
        json!([
            {"spell":78,"status":"rejected","reason":"ability_requires_weapon"}
        ])
    );
    let readable = fixture.cli().args(args).output().unwrap();
    assert!(String::from_utf8_lossy(&readable.stdout).contains("\n  \"data\""));
    let report = success(
        fixture
            .cli()
            .args(["combat", "explain", "--lane", "7", "--offline", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(report["data"]["pending_action"]["status"], "dispatched");
    assert_eq!(report["data"]["rotation"]["selected"]["rank"], 2);
    assert_eq!(
        report["data"]["rotation"]["decision_reason"],
        "priority_selected"
    );
    assert!(report["data"]["last_confirmed_result"].is_null());
    let wrong_lane = fixture
        .cli()
        .args(["combat", "explain", "--lane", "8", "--offline", "--json"])
        .output()
        .unwrap();
    assert!(!wrong_lane.status.success());
    assert!(String::from_utf8_lossy(&wrong_lane.stderr).contains("snapshot_unavailable"));

    fs::write(
        &path,
        json!({"format_version":1,"lane":7,"run_id":"combat-fixture","unix_ms":1}).to_string(),
    )
    .unwrap();
    let legacy = success(fixture.cli().args(args).arg("--json").output().unwrap());
    assert_eq!(legacy["evidence"], "not_recorded");
    assert!(legacy["data"].is_null());
}

#[test]
fn combined_milestone_reports_cast_fallback_and_talent_provenance_separately() {
    use wow_infra::logging::structured::diagnostic_snapshot_path;
    let fixture = Fixture::new();
    let first = diagnostic_snapshot_path(&fixture.0.join("logs"), LaneId(7));
    let second = diagnostic_snapshot_path(&fixture.0.join("logs"), LaneId(8));
    fs::create_dir_all(first.parent().unwrap()).unwrap();
    let provenance = json!({"character":42,"world_entry_revision":5,"observation_revision":17});
    fs::write(
        &first,
        json!({
            "format_version":1,"lane":7,"run_id":"same","unix_ms":1,
            "character":{"class_id":1,"level":10},
            "talent_progression":{"unspent_talent_points":0,"talent_observation":provenance},
            "combat":{"rotation":{"stage":"class_priority","selected":{"spell":78},
                "candidates":[{"spell":78,"status":"selected"}],"fallback_reason":null},
                "last_confirmed_result":{"spell":78,"status":"confirmed"}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(&second, json!({
        "format_version":1,"lane":8,"run_id":"same","unix_ms":1,
        "character":{"class_id":1,"level":10},
        "talent_progression":{"unspent_talent_points":null,"talent_observation":null},
        "combat":{"rotation":{"stage":"melee_fallback","selected":null,
            "candidates":[{"spell":78,"status":"rejected","reason":"ability_insufficient_resource"}],
            "fallback_reason":"no_ready_class_ability"}}
    }).to_string()).unwrap();

    let get = |group, op, lane| {
        success(
            fixture
                .cli()
                .args([group, op, "--lane", lane, "--offline", "--json"])
                .output()
                .unwrap(),
        )
    };
    let first_combat = get("combat", "explain", "7");
    let second_combat = get("combat", "explain", "8");
    assert_eq!(first_combat["data"]["rotation"]["selected"]["spell"], 78);
    assert_eq!(
        first_combat["data"]["last_confirmed_result"]["status"],
        "confirmed"
    );
    assert!(first_combat["data"]["rotation"]["fallback_reason"].is_null());
    assert!(second_combat["data"]["rotation"]["selected"].is_null());
    assert_eq!(
        second_combat["data"]["rotation"]["fallback_reason"],
        "no_ready_class_ability"
    );
    assert!(second_combat["data"]["last_confirmed_result"].is_null());
    assert_eq!(
        get("talents", "status", "7")["data"]["state"],
        json!({"unspent_talent_points":0,"talent_observation":provenance})
    );
    let unknown = get("talents", "status", "8");
    assert!(unknown["data"]["state"]["unspent_talent_points"].is_null());
    assert!(unknown["data"]["state"]["talent_observation"].is_null());
}

#[test]
fn talent_history_uses_bounded_attributed_progression_events() {
    let fixture = Fixture::new();
    let log = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Transition,
        LaneId(7),
    );
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    let base = |sequence, run: &str, kind: &str, status: &str| {
        json!({
            "format_version":1,"lane":7,"run_id":run,"unix_ms":sequence,"sequence":sequence,
            "record_type":kind,"stream":"transitions","status":status
        })
    };
    let rows = [
        base(1, "mine", "talent_progression", "awaiting_confirmation"),
        base(2, "mine", "talent_progression", "confirmed"),
        base(3, "different", "talent_progression", "not_confirmed"),
        base(4, "mine", "talent_unrelated", "cancelled"),
    ];
    fs::write(
        &log,
        rows.iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )
    .unwrap();
    let report = success(
        fixture
            .cli()
            .args([
                "talents",
                "history",
                "--lane",
                "7",
                "--run",
                "mine",
                "--offline",
                "--json",
                "--limit",
                "1",
            ])
            .output()
            .unwrap(),
    );
    let rows = report
        .as_array()
        .or_else(|| report["data"].as_array())
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["status"], "confirmed");
    assert_eq!(rows[0]["run_id"], "mine");
}

#[test]
fn movement_reports_isolate_appended_workers_before_filtering_and_sorting() {
    let fixture = Fixture::new();
    let path = diagnostic_path(
        &fixture.0.join("logs"),
        DiagnosticStream::Navigation,
        LaneId(1),
    );
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let read = |group, op| {
        let report = success(
            fixture
                .cli()
                .args(["--offline", "--lane", "1", group, op, "--json"])
                .output()
                .unwrap(),
        );
        assert!(!report.to_string().contains("_summary_worker"));
        report
    };
    let start = "run_started";
    let step = "movement_step_selected";
    let reject = "movement_step_rejected";
    let stale = "movement_route_discarded_stale";
    let write = |rows: &[(u64, u64, &str, u64, i32)]| {
        let lines = rows
            .iter()
            .map(|&(seq, time, kind, id, x)| {
                let row = json!({"format_version":1,"lane":1,"run_id":"audit","unix_ms":time,
                "sequence":seq,"record_type":kind,"movement_id":id,"reason":"fixture",
                "from":{"x":0,"y":0,"z":0},"to":{"x":x,"y":0,"z":0}});
                format!("{row}\n")
            })
            .collect::<String>();
        fs::write(&path, lines).unwrap();
    };
    write(&[
        (1, 1, start, 1, 0),
        (2, 2, step, 1, 3),
        (3, 3, reject, 1, 0),
        (4, 4, reject, 1, 0),
        (5, 5, stale, 1, 0),
        (1, 60001, start, 1, 0),
        (2, 60002, step, 1, -3),
        (3, 60003, reject, 1, 0),
        (4, 60004, reject, 1, 0),
    ]);
    let stuck = read("movement", "stuck");
    assert_eq!(stuck["quality"]["sequence_regressions"], 0);
    assert_eq!(stuck["metrics"]["selected_net_yards"], 6.0);
    assert_eq!(stuck["metrics"]["findings"], json!([]));
    let q = read("movement", "quality");
    let p = read("performance", "movement");
    assert!(q["data"]["max_abs_planned_heading_change_deg"].is_null());
    for stats in [&q["data"]["timing"], &p["performance"]] {
        assert_eq!(
            stats["recorded_route_cancellations_or_rejections"]["fixture"],
            1
        );
        let intervals = &stats["within_route_step_interval_ms"];
        assert_eq!(intervals["count"], 0);
        assert!(intervals["median_ms"].is_null() && intervals["p95_ms"].is_null());
    }
    assert_eq!(
        read("movement", "interruptions")["data"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|v| v["type"] == stale)
            .count(),
        1
    );
    write(&[
        (1, 1, start, 1, 0),
        (2, 2, step, 1, 3),
        (3, 9, step, 1, -3),
        (4, 10, reject, 1, 0),
        (5, 11, reject, 1, 0),
        (6, 12, reject, 1, 0),
        (7, 13, step, 2, 3),
        (8, 14, stale, 1, 0),
    ]);
    let q = read("movement", "quality");
    assert_eq!(q["data"]["max_abs_planned_heading_change_deg"], 180.0);
    assert_eq!(
        q["data"]["timing"]["within_route_step_interval_ms"]["median_ms"],
        7
    );
    assert_eq!(
        q["data"]["timing"]["recorded_route_cancellations_or_rejections"]["fixture"],
        1
    );
    assert_eq!(
        read("movement", "transitions")["data"][0]["previous_movement_id"],
        1
    );
    assert_eq!(
        read("movement", "stuck")["metrics"]["findings"][0],
        "NAV_REPEATED_REJECTION"
    );
    write(&[
        (1, 2, step, 1, 3),
        (1, 4, start, 1, 0),
        (3, 1, step, 1, -3),
        (3, 5, reject, 1, 0),
    ]);
    let q = read("movement", "quality");
    assert_eq!(q["quality"]["sequence_gaps"], 1);
    assert_eq!(q["quality"]["sequence_regressions"], 1);
    assert!(q["data"]["max_abs_planned_heading_change_deg"].is_null());
}
