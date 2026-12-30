use anyhow::{Context, Result, bail};
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wow_control_proto::OperatorOperation as Op;
#[cfg(unix)]
use wow_control_proto::OperatorRequest;
use wow_infra::{
    config::data_dir::AppPaths,
    logging::structured::{DiagnosticStream, diagnostic_snapshot_path},
};
mod action_preview;
mod capture_benchmark;
mod capture_report;
mod combat_diagnostics;
mod connection;
mod development;
mod diagnosis;
mod events;
mod live_action;
mod movement_quality;
mod performance;
mod quest_intelligence;
mod replay;
mod service_files;

const GROUPS: &[(&str, &str)] = &[
    ("connection", "status"),
    (
        "equipment",
        "status weapons proficiencies candidates rejected history explain recovery",
    ),
    ("bot", "list status snapshot pause resume auto manual"),
    ("log", "start mark status stop"),
    ("chat", "run list"),
    ("events", "query tail wait count export"),
    ("benchmark", "capture"),
    (
        "debug",
        "errors timeline bundle capture report explain action-preview action-run action-submit action-status action-history emote hold sit stand replan-route",
    ),
    (
        "navigation",
        "status route waypoints geometry history export replay failures explain surfaces alternatives",
    ),
    (
        "movement",
        "progress history stuck explain continuity reconciliation stalls quality transitions turns terrain interruptions",
    ),
    ("watchdog", "status history"),
    ("facing", "summary history explain"),
    ("scheduler", "deadlines latency"),
    ("metrics", "summary counters watch"),
    (
        "performance",
        "summary actions world movement capture watch",
    ),
    ("world", "state nearby"),
    (
        "character",
        "status position inventory equipment spells talents skills professions buffs cooldowns progression",
    ),
    (
        "quest",
        "list progress available start search objectives blockers priorities explain turn-ins plan report candidates chain prerequisites prereqs capabilities",
    ),
    ("progress", "report"),
    ("memory", "inspect"),
    ("craft", "recipes"),
    ("mission", "current history explain cancel"),
    ("decision", "current history rejected explain"),
    (
        "combat",
        "status history encounter attackers pet rotation candidates rejected resources cooldowns explain",
    ),
    (
        "talents",
        "status build available next explain history validate",
    ),
    ("training", "missing affordable history"),
    ("development", "coverage missing classes regressions"),
    (
        "survival",
        "status threats explain escape-routes flee recovery pet decisions",
    ),
    ("death", "status history corpse"),
    ("config", "effective validate diff"),
    ("replay", "run compare verify"),
    ("test", "assert"),
];
const SIMPLE: &[&str] = &[
    "status",
    "health",
    "doctor",
    "why",
    "compare",
    "diagnose",
    "schema",
    "capabilities",
    "version",
];
/// The first positional slot usually selects a bot/lane. A few historical
/// commands give that slot another meaning; keep those operands distinct
/// from the lane selector and preserve their ordering.
fn positional_value_name(group: &str, op: &str) -> &'static str {
    match (group, op) {
        ("schema", _) => "TOPIC",
        ("craft", "recipes") => "RECIPE_FILTER",
        ("quest", "explain" | "chain" | "prerequisites" | "prereqs") => "QUEST_ID",
        ("equipment", "explain") => "ITEM_ID",
        ("facing", "explain") => "FACING_ID",
        ("navigation" | "movement", "explain") => "MOVEMENT_ID",
        ("connection", "status") => "LANE",
        // These file/catalog operations have always ignored the optional
        // positional value. Keep accepting it for compatibility, not as a
        // documented lane selector.
        ("debug", "action-preview" | "action-run")
        | ("navigation", "replay")
        | ("replay", _)
        | ("chat", "list")
        | ("quest", "capabilities")
        | ("config", "validate" | "diff")
        | ("version" | "capabilities", _) => "UNUSED",
        _ => "SELECTOR",
    }
}

fn selector_arg(group: &str, op: &str) -> Arg {
    let name = positional_value_name(group, op);
    if name == "UNUSED" {
        return Arg::new("selector").hide(true);
    }
    let help = match name {
        "SELECTOR" => "Bot alias or numeric lane (alternatively --bot or --lane where unambiguous)",
        "LANE" => "Numeric lane (alternatively --lane)",
        "TOPIC" => "Schema topic; omitted defaults to event",
        "RECIPE_FILTER" => "Recipe name, spell ID or profession skill ID",
        "QUEST_ID" => "Quest ID; use --bot or --lane for a separate lane selection when applicable",
        "ITEM_ID" => "Item ID; select the lane separately with --bot or --lane",
        "FACING_ID" => "Facing action ID; select the lane separately with --bot or --lane",
        "MOVEMENT_ID" => "Movement ID; select the lane separately with --bot or --lane",
        _ => unreachable!("known positional value name"),
    };
    Arg::new("selector").value_name(name).help(help)
}

/// Resolve only actual lane selectors. Historically the positional form took
/// priority over --bot and --lane; retain repeated identical values but
/// reject conflicting requests before contacting the supervisor.
fn resolve_selector<'a>(
    positional: Option<&'a str>,
    bot: Option<&'a str>,
    lane: Option<&'a str>,
) -> Result<Option<&'a str>> {
    anyhow::ensure!(
        lane.is_none_or(|value| value.parse::<u64>().is_ok()),
        "invalid_lane_selector"
    );
    let mut values = [positional, bot, lane].into_iter().flatten();
    let first = values.next();
    anyhow::ensure!(
        values.all(|value| Some(value) == first),
        "conflicting_selectors"
    );
    Ok(first)
}

fn cli() -> Command {
    let mut app = Command::new("wowctl")
        .about("Local WoW Bot diagnostics and controls. Use --home for detached or historical runs.")
        .after_help("Canonical: wowctl <group> <command> [SELECTOR] [arguments] [options]. Select one bot by alias or numeric lane; --bot and --lane are alternatives where unambiguous. Use --help on a command for its exact arguments.")
        .subcommand_required(true);
    for (group, ops) in GROUPS {
        let mut cmd = Command::new(*group).subcommand_required(true);
        if *group == "chat" {
            cmd = cmd.about("Use the existing in-game commands from the local CLI");
        }
        if *group == "log" {
            cmd = cmd.about("Control a real-client packet and movement capture");
        }
        if *group == "development" {
            cmd = cmd.about("Query the compiled gameplay development inventory offline");
        }
        for op in ops.split_whitespace() {
            if (*group, op) == ("benchmark", "capture") {
                cmd = cmd.subcommand(capture_benchmark::command());
                continue;
            }
            if (*group, op) == ("debug", "report") {
                cmd = cmd.subcommand(capture_report::command());
                continue;
            }
            if *group == "development" {
                cmd = cmd.subcommand(Command::new(op).about(development::description(op)));
                continue;
            }
            let mut subcommand = Command::new(op).arg(selector_arg(group, op));
            if (*group, op) == ("talents", "history") {
                subcommand = subcommand.about(
                    "Show bounded retained talent progression events for the selected lane and run",
                );
            }
            if (*group, op) == ("debug", "action-submit") {
                subcommand = subcommand
                    .about("Submit one typed local debug action; requires --execute and an explicit selector")
                    .arg(
                    Arg::new("action-json")
                        .long("action-json")
                        .help("One explicitly typed JSON debug action; use instead of --input"),
                );
            }
            if *group == "debug" && live_action::is_alias(op) {
                subcommand = subcommand
                    .about(live_action::alias_description(op))
                    .after_help("Requires --execute and an explicit selector.")
                    .mut_arg("selector", |arg| {
                        let arg = arg.required(matches!(op, "emote" | "hold"));
                        if matches!(op, "emote" | "hold") {
                            arg.help(
                                "Bot alias or numeric lane; required before the action argument",
                            )
                        } else {
                            arg
                        }
                    });
            }
            if (*group, op) == ("debug", "emote") {
                subcommand = subcommand.arg(
                    Arg::new("emote")
                        .required(true)
                        .value_name("EMOTE")
                        .value_parser(clap::builder::ValueParser::new(
                            live_action::parse_emote_name,
                        ))
                        .help("wave, bow, cheer, clap, laugh, salute, dance, or shrug"),
                );
            }
            if (*group, op) == ("debug", "hold") {
                subcommand = subcommand.arg(
                    Arg::new("seconds")
                        .required(true)
                        .value_name("SECONDS")
                        .value_parser(
                            clap::value_parser!(u16)
                                .range(1..=i64::from(wow_domain::MAX_DEBUG_HOLD_SECONDS)),
                        )
                        .help("Bounded hold duration in seconds"),
                );
            }
            if (*group, op) == ("debug", "action-status") {
                subcommand = subcommand
                    .about("Inspect the receipt for one debug action")
                    .arg(
                        Arg::new("request-id")
                            .long("request-id")
                            .value_name("REQUEST_ID")
                            .required(true),
                    );
            }
            if (*group, op) == ("chat", "run") {
                subcommand = subcommand
                    .about("Run a recognized local command; use --dry-run to validate only")
                    .mut_arg("selector", |arg| {
                        arg.required(true)
                            .help("Bot alias or numeric lane; required before the command")
                    })
                    .arg(Arg::new("command").value_name("COMMAND").required(true))
                    .arg(
                        Arg::new("confirm-forget")
                            .long("confirm-forget")
                            .action(ArgAction::SetTrue),
                    );
            }
            if *group == "log" && matches!(op, "start" | "mark") {
                subcommand = subcommand.arg(Arg::new("label").long("label"));
            }
            cmd = cmd.subcommand(subcommand);
        }
        #[cfg(debug_assertions)]
        if *group == "debug" {
            cmd = cmd
                .subcommand(
                    Command::new("chat-say")
                        .about("Debug-only: send one exact ordinary /say message")
                        .arg(
                            selector_arg("debug", "").required(true).help(
                                "Bot alias or numeric lane; required before the debug argument",
                            ),
                        )
                        .arg(Arg::new("text").required(true)),
                )
                .subcommand(
                    Command::new("gm-cmd")
                        .about("Debug-only: send one GM dot-command to the private realm")
                        .arg(
                            selector_arg("debug", "").required(true).help(
                                "Bot alias or numeric lane; required before the debug argument",
                            ),
                        )
                        .arg(
                            Arg::new("command")
                                .required(true)
                                .num_args(1..)
                                .trailing_var_arg(true),
                        ),
                );
        }
        app = app.subcommand(cmd);
    }
    for s in SIMPLE {
        let mut cmd = Command::new(*s).arg(selector_arg(s, ""));
        if *s == "compare" {
            cmd = cmd
                .about("Compare two retained runs on one lane")
                .arg(Arg::new("before").long("before").required(true))
                .arg(Arg::new("after").long("after").required(true))
                .arg(
                    Arg::new("before-home")
                        .long("before-home")
                        .help("Separate bot data root for the earlier run"),
                );
        } else if *s == "diagnose" {
            cmd = cmd.about("Summarize retained quest, facing, scheduler and navigation evidence");
        }
        app = app.subcommand(cmd)
    }
    for (name, hint) in [
        ("home", "Bot data root"),
        (
            "bot",
            "Bot alias or numeric lane (alternative to the positional selector)",
        ),
        (
            "lane",
            "Numeric lane, including offline queries (alternative to the positional selector)",
        ),
        ("run", "Historical run ID"),
        (
            "type",
            "Exact record_type (for example movement_step_rejected)",
        ),
        ("category", "Comma-separated stream directories"),
        (
            "level",
            "Comma-separated warning,error; inferred from structured evidence",
        ),
        ("include", "Comma-separated snapshot sections"),
        ("since", "History window in seconds"),
        ("limit", "Maximum rows (1..10000)"),
        ("timeout", "Operator wait limit in seconds"),
        (
            "duration",
            "Explicit diagnostic capture duration in seconds",
        ),
        ("output", "New output file or bundle directory"),
        ("profile", "Capture polling or synthetic benchmark preset"),
        ("poll-ms", "Capture polling override (100–500 milliseconds)"),
        (
            "input",
            "JSON replay, baseline, model proposal or typed action file",
        ),
        ("fixture", "Synthetic state file for offline action preview"),
        ("candidate", "Candidate JSON file"),
        ("data-root", "AzerothCore data root for route replay"),
        ("fields", "Comma-separated dotted JSON paths"),
        ("config", "TOML input"),
        ("expect", "Expected JSON value for test assert"),
        ("format", "json, svg or geojson"),
    ] {
        let arg = Arg::new(name).long(name).global(true).help(hint);
        app = app.arg(match name {
            "bot" => arg.value_name("SELECTOR"),
            "lane" => arg.value_name("LANE"),
            _ => arg,
        });
    }
    for flag in ["json", "jsonl", "follow", "offline", "dry-run", "execute"] {
        app = app.arg(
            Arg::new(flag)
                .long(flag)
                .global(true)
                .action(ArgAction::SetTrue),
        )
    }
    app.subcommand(service_files::command()).subcommand(
        Command::new("generate").about("Offline native data generators; use generate --help"),
    )
}
fn val<'a>(m: &'a ArgMatches, k: &str) -> Option<&'a str> {
    m.get_one::<String>(k).map(String::as_str)
}
fn need<'a>(m: &'a ArgMatches, k: &str) -> Result<&'a str> {
    val(m, k).with_context(|| format!("missing --{k}"))
}
fn seconds(m: &ArgMatches, k: &str, default: u64) -> Result<u64> {
    let n = val(m, k)
        .map(|s| s.trim_end_matches('s').parse::<u64>())
        .transpose()?
        .unwrap_or(default);
    anyhow::ensure!(n <= 86400, "time exceeds 86400 seconds");
    Ok(n)
}
fn now() -> u64 {
    wow_domain::time::Millis::wall_clock_now().0
}
#[cfg(unix)]
fn request(root: &Path, operation: Op, selector: Option<&str>) -> Result<Value> {
    use std::os::unix::{
        fs::{FileTypeExt, MetadataExt},
        net::UnixStream,
    };
    let path = root.join("state/operator/ctl");
    wow_infra::security::paths::reject_symlink_path(&path)?;
    let directory =
        fs::metadata(path.parent().expect("socket directory")).context("supervisor_unavailable")?;
    let socket = fs::symlink_metadata(&path).context("supervisor_unavailable")?;
    let owner = fs::metadata(root)?.uid();
    anyhow::ensure!(
        socket.file_type().is_socket()
            && directory.mode() & 0o077 == 0
            && socket.uid() == owner
            && directory.uid() == owner,
        "unsafe_operator_endpoint"
    );
    let mut conn = UnixStream::connect(path).context("supervisor_unavailable")?;
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    conn.set_write_timeout(Some(Duration::from_secs(3)))?;
    conn.write_all(&serde_json::to_vec(&OperatorRequest {
        version: 1,
        operation,
        selector: selector.map(str::to_owned),
    })?)?;
    conn.shutdown(std::net::Shutdown::Write)?;
    let reply: Value = serde_json::from_reader(conn.take(1024 * 1024))
        .context("operator response not confirmed; request outcome unknown")?;
    if let Some(e) = reply.get("error") {
        let code = e.as_str().unwrap_or("invalid_operator_reply");
        if code == "local_command_failed"
            && let Some(detail) = reply["detail"].as_str()
        {
            bail!("{code}: {detail}");
        }
        bail!("{code}")
    }
    Ok(reply)
}
#[cfg(not(unix))]
fn request(_: &Path, _: Op, _: Option<&str>) -> Result<Value> {
    bail!("local_controls_unsupported")
}
fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_reader(
        fs::File::open(path)?.take(16 * 1024 * 1024),
    )?)
}
fn create_output(path: &Path) -> Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    Ok(options.write(true).create_new(true).open(path)?)
}

fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    create_output(path)?.write_all(bytes)?;
    Ok(())
}
fn emit(m: &ArgMatches, v: &Value) -> Result<()> {
    let data = if let Some(fields) = val(m, "fields") {
        let mut out = json!({});
        for path in fields.split(',') {
            out[path] = field(v, path)?.clone()
        }
        out
    } else if let Some(sections) = val(m, "include") {
        let mut out = json!({});
        for section in sections.split(',') {
            out[section] = v.get(section).context("field_unavailable")?.clone();
        }
        for name in [
            "format_version",
            "lane",
            "run_id",
            "unix_ms",
            "age_ms",
            "offline",
            "stale",
        ] {
            if let Some(value) = v.get(name) {
                out[name] = value.clone();
            }
        }
        out
    } else {
        v.clone()
    };
    let mut data = data;
    if let Some(object) = data.as_object_mut() {
        object.entry("format_version").or_insert(json!(1));
        object
            .entry("cli_version")
            .or_insert(json!(env!("CARGO_PKG_VERSION")));
    }
    let mut stdout = std::io::stdout().lock();
    if m.get_flag("json") || m.get_flag("jsonl") {
        serde_json::to_writer(&mut stdout, &data)?
    } else {
        serde_json::to_writer_pretty(&mut stdout, &data)?
    }
    writeln!(stdout)?;
    Ok(())
}
fn field<'a>(v: &'a Value, path: &str) -> Result<&'a Value> {
    path.split('.')
        .try_fold(v, |v, k| v.get(k).context("field_unavailable"))
}
fn main() {
    let arguments: Vec<_> = std::env::args_os().collect();
    // Generators keep their old arguments (including OS-native paths) instead of
    // interpreting similarly named global diagnostic flags.
    if arguments
        .get(1)
        .is_some_and(|argument| argument == "generate")
    {
        if let Err(error) = world_knowledge_gen::run_cli("wowctl generate", &arguments[2..]) {
            eprintln!("wowctl generate: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    let m = cli().get_matches_from(arguments);
    if let Some(args) = m
        .subcommand_matches("debug")
        .and_then(|debug| debug.subcommand_matches("report"))
    {
        if m.get_flag("execute") {
            eprintln!("wowctl debug report: this command is offline only");
            std::process::exit(2);
        }
        match capture_report::run(args) {
            Ok(code) => std::process::exit(i32::from(code)),
            Err(error) => {
                eprintln!("wowctl debug report: {error}");
                std::process::exit(1);
            }
        }
    }
    if let Some(args) = m
        .subcommand_matches("benchmark")
        .and_then(|bench| bench.subcommand_matches("capture"))
    {
        if m.get_flag("execute") {
            eprintln!("wowctl benchmark capture: this command is offline only");
            std::process::exit(2);
        }
        match capture_benchmark::run(args) {
            Ok(code) => std::process::exit(i32::from(code)),
            Err(error) => {
                eprintln!("wowctl benchmark capture: {error}");
                std::process::exit(1);
            }
        }
    }
    if let Err(e) = execute(&m) {
        let reason = e.to_string();
        let code = match reason.as_str() {
            "invalid_arguments"
            | "unknown_schema"
            | "confirmation_required"
            | "conflicting_selectors"
            | "invalid_lane_selector" => 2,
            "timeout" => 5,
            "supervisor_unavailable"
            | "unsafe_operator_endpoint"
            | "local_controls_unsupported" => 3,
            "unknown_lane" | "ambiguous_lane" | "character_unavailable" => 4,
            "snapshot_unavailable" | "field_unavailable" => 6,
            "command_rejected" | "dispatch_unavailable" => 7,
            _ if reason.starts_with("local_command_failed:") => 7,
            "assertion_failed" => 9,
            _ => 1,
        };
        let message = match reason.as_str() {
            "local_controls_unsupported" => {
                "Live controls require a Unix supervisor socket. For saved reports use --offline --lane <number>."
            }
            "invalid_lane_selector" => "--lane requires a numeric lane; use --bot for a bot alias.",
            "conflicting_selectors" => {
                "Conflicting lane selectors: use one positional selector, --bot or --lane."
            }
            _ => &reason,
        };
        eprintln!(
            "{}",
            json!({"ok":false,"format_version":1,"error":{"code":reason,"message":message},"exit_code":code})
        );
        std::process::exit(code)
    }
}

fn schemas(selector: Option<&str>) -> Result<Value> {
    let topic = selector.unwrap_or("event");
    let fields = match topic {
        "event" => &[
            "format_version",
            "unix_ms",
            "run_id",
            "sequence",
            "lane",
            "record_type",
            "stream",
        ][..],
        "movement_step_rejected" | "navigation.step_rejected" => &[
            "work_id",
            "movement_id",
            "locomotion",
            "reason",
            "attempt",
            "from",
            "destination",
            "maximum_step",
            "acceptable_range",
            "use_3d_arrival",
            "geometry",
            "route",
        ][..],
        "debug.action_preview" => return Ok(action_preview::schema(false)),
        "debug.action_run" => return Ok(action_preview::schema(true)),
        "debug.action_submit" => return Ok(live_action::schema()),
        "combat.rotation" | "combat.explain" | "combat.candidates" | "combat.rejected"
        | "combat.resources" | "combat.cooldowns" => &[
            "format_version",
            "lane",
            "run_id",
            "unix_ms",
            "age_ms",
            "stale",
            "offline",
            "evidence",
            "data",
        ][..],
        "bot.snapshot" => &[
            "format_version",
            "lane",
            "run_id",
            "unix_ms",
            "age_ms",
            "stale",
            "offline",
            "character",
            "world",
            "position",
            "quest",
            "memory",
            "combat",
            "survival",
            "death",
            "mission",
            "decision",
            "navigation",
            "pause",
            "in_world",
            "dropped_records",
        ][..],
        _ => bail!("unknown_schema"),
    };
    Ok(json!({"format_version":1,"topic":topic,"fields":fields,
        "notes":"Historical records may omit fields. Null means unavailable.",
        "event_sequence_scope":"run, lane and stream","time_unit":"milliseconds UTC"}))
}

fn read_snapshot(paths: &AppPaths, lane: u64) -> Result<Value> {
    let path = diagnostic_snapshot_path(&paths.logs, wow_domain::LaneId(lane));
    let snapshot = read_json(&path)?;
    anyhow::ensure!(
        snapshot["format_version"] == 1
            && snapshot["lane"] == lane
            && snapshot["run_id"].as_str().is_some()
            && snapshot["unix_ms"].as_u64().is_some(),
        "snapshot_unavailable"
    );
    Ok(snapshot)
}

/// A read-only explanation from recorded fields, not a reconstruction of policy.
fn why_status(snapshot: &Value, rows: &[Value], lane: u64, run: Option<&str>) -> Value {
    let waiting = rows.iter().rev().find(|row| {
        row["stream"] == "transitions"
            && row["record_type"] == "scheduler_waiting"
            && row["lane"].as_u64() == Some(lane)
            && run.is_some()
            && row["run_id"].as_str() == run
            && row["category"].is_string()
    });
    json!({
        "lane": lane,
        "run_id": run,
        "snapshot_unix_ms": snapshot["unix_ms"],
        "snapshot_age_ms": snapshot["age_ms"],
        "snapshot_available": !snapshot.is_null(),
        "offline": snapshot["offline"],
        "activation": snapshot["activation"],
        "last_recorded_wait": waiting.map(|row| json!({
            "category": row["category"],
            "unix_ms": row["unix_ms"],
            "mission_id": row["mission_id"],
            "scope": "historical_lane_run_record",
        })),
        "snapshot_wait_category": snapshot["decision"]["wait_category"],
        "snapshot_hold_remaining_ms": snapshot["decision"]["debug_hold_remaining_ms"],
        "confirmation": "recorded_evidence_only",
    })
}

fn snapshot_age(ts: &Value) -> Option<u64> {
    now().checked_sub(ts.as_u64()?)
}

fn snapshot_for_run(paths: &AppPaths, lane: u64, run: Option<&str>, offline: bool) -> Value {
    let mut snap = read_snapshot(paths, lane)
        .ok()
        .filter(|v| run.is_none_or(|id| v["run_id"] == id))
        .unwrap_or_default();
    if !snap.is_null() {
        let age = snapshot_age(&snap["unix_ms"]);
        snap["age_ms"] = json!(age);
        snap["offline"] = json!(offline);
        snap["stale"] = json!(offline || age.is_none_or(|age| age > 2000));
    }
    snap
}

/// Inspect only evidence published by the selected worker snapshot. A missing
/// field is not evidence that the operation found zero objectives or blockers.
fn equipment_view(report: &Value, op: &str, item: Option<u64>) -> Value {
    let Some(rows) = report["candidates"].as_array() else {
        return Value::Null;
    };
    match op {
        "status" => report.clone(),
        "recovery" => report["recovery"].clone(),
        "explain" => rows
            .iter()
            .find(|r| r["item"].as_u64() == item)
            .cloned()
            .unwrap_or_default(),
        "proficiencies" => json!({"known":report["skills_known"],"skills":report["skills"]}),
        _ => Value::Array(
            rows.iter()
                .filter(|r| match op {
                    "weapons" => r["weapon"] == true,
                    "rejected" => !r["reason"].is_null(),
                    _ => true,
                })
                .cloned()
                .collect(),
        ),
    }
}

fn restoration_snapshot_view(snap: &Value, group: &str, op: &str) -> Option<Value> {
    let quest = &snap["quest"];
    let recorded = match (group, op) {
        ("quest", "search") => quest.get("search").filter(|value| value.is_object()),
        ("quest", "objectives") => quest.get("active").filter(|value| value.is_array()),
        ("quest", "blockers") => quest.get("blockers").filter(|value| value.is_array()),
        ("memory", "inspect") => {
            // This command never opens a memory backend or returns private records.
            let memory = &snap["memory"];
            if memory["scope"] != "session" {
                return Some(Value::Null);
            }
            let mut summary = ["remembered_class_trainers", "remembered_bankers"]
                .into_iter()
                .filter_map(|key| {
                    memory[key]
                        .as_u64()
                        .map(|count| (key.to_owned(), json!(count)))
                })
                .collect::<serde_json::Map<_, _>>();
            if memory["reconnect_scope"] == "same_worker_same_character"
                && let Some(count) = memory["death_risk_count"].as_u64()
            {
                summary.insert(
                    "reconnect_scope".into(),
                    json!("same_worker_same_character"),
                );
                summary.insert("death_risk_count".into(), json!(count));
            }
            if summary.is_empty() {
                return Some(Value::Null);
            }
            summary.insert("scope".into(), json!("session"));
            return Some(Value::Object(summary));
        }
        _ => return None,
    };
    Some(recorded.cloned().unwrap_or_default())
}

fn create_bundle_dir(path: &Path) -> Result<()> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let mut builder = builder;
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        wow_infra::security::paths::reject_symlink_path(path)?;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

fn compare_effective_config(
    live: &Value,
    file: &Value,
    ignored: &[wow_infra::config::source::IgnoredRuntimeTuning],
) -> Value {
    let tuning_matches = live["tuning"] == file["tuning"];
    let exposed = |config: &Value| {
        json!({
            "worker_queue":config["worker_queue"],
            "handshake_timeout_ms":config["handshake_timeout_ms"],
        })
    };
    let live_limits = exposed(live);
    let file_limits = exposed(file);
    json!({"format_version":1,"matches":tuning_matches && live_limits==file_limits,
        "tuning_matches":tuning_matches, "live":live["tuning"],"file":file["tuning"],
        "live_limits":live_limits,"file_limits":file_limits,
        "ignored_runtime_tuning":ignored})
}

fn execute(m: &ArgMatches) -> Result<()> {
    let (group, g) = m.subcommand().unwrap();
    anyhow::ensure!(
        group != "generate",
        "invoke generators as wowctl generate <command>"
    );
    if group == "service-files" {
        anyhow::ensure!(!m.get_flag("execute"), "invalid_arguments");
        return service_files::run(g);
    }
    let (op, args) = g.subcommand().unwrap_or(("", g));
    if group == "development" {
        anyhow::ensure!(
            !m.get_flag("execute") && !m.get_flag("dry-run") && !m.get_flag("follow"),
            "invalid_arguments"
        );
        return emit(m, &development::view(op)?);
    }
    let typed_debug = group == "debug" && (op == "action-submit" || live_action::is_alias(op));
    // A clap positional requires("execute") fires before a global flag
    // placed earlier in the command is propagated. Validate once here,
    // after parsing and before any state access, regardless of flag order.
    anyhow::ensure!(!typed_debug || m.get_flag("execute"), "invalid_arguments");
    let positional = val(args, "selector");
    let bot = val(m, "bot");
    let lane = val(m, "lane");
    // Catalog-only arguments historically accepted a fallback global flag.
    // Preserve that compatibility without treating the actual operand as a lane.
    let positional_kind = positional_value_name(group, op);
    let selector = if matches!(positional_kind, "TOPIC" | "RECIPE_FILTER" | "UNUSED")
        || matches!(
            (group, op),
            ("quest", "chain" | "prerequisites" | "prereqs")
        )
        || ((group, op) == ("performance", "capture") && val(m, "input").is_some())
    {
        positional.or(bot).or(lane)
    } else {
        let lane_positional = matches!(positional_kind, "SELECTOR" | "LANE")
            .then_some(positional)
            .flatten();
        resolve_selector(lane_positional, bot, lane)?
    };
    let preview_chat = if group == "chat" {
        use wow_policy::chat_commands::{self, LocalCommand, bot::BotCommand};
        anyhow::ensure!(
            !m.get_flag("execute") && !m.get_flag("follow"),
            "invalid_arguments"
        );
        if op == "list" {
            return emit(m, &json!({"commands": chat_commands::bot::HELP_LINES}));
        }
        let text = need(args, "command")?;
        anyhow::ensure!(
            text.len() <= 640 && !text.chars().any(char::is_control),
            "invalid_arguments"
        );
        let parsed = chat_commands::parse(text, wow_domain::MissionId(0))
            .map_err(|detail| anyhow::anyhow!("local_command_failed: {detail}"))?
            .context("invalid_arguments")?;
        #[cfg(debug_assertions)]
        anyhow::ensure!(
            !matches!(parsed, LocalCommand::DebugSay(_) | LocalCommand::DebugGm(_)),
            "invalid_arguments"
        );
        let destructive = matches!(parsed, LocalCommand::Bot(BotCommand::Forget));
        let confirm_forget = args.get_flag("confirm-forget");
        if m.get_flag("dry-run") {
            return emit(
                m,
                &json!({"recognized":true,"dispatched":false,"requires_confirmation":destructive}),
            );
        }
        anyhow::ensure!(!destructive || confirm_forget, "confirmation_required");
        anyhow::ensure!(!confirm_forget || destructive, "invalid_arguments");
        Some(Op::AttendedChat {
            command: text.to_owned(),
            confirm_forget,
        })
    } else {
        None
    };
    if group == "quest" && matches!(op, "chain" | "prerequisites" | "prereqs" | "capabilities") {
        anyhow::ensure!(!m.get_flag("dry-run"), "invalid_arguments");
        let quest = if op == "capabilities" {
            None
        } else {
            Some(
                val(args, "selector")
                    .and_then(|value| value.parse::<u32>().ok())
                    .filter(|value| *value != 0)
                    .context("invalid_arguments")?,
            )
        };
        return emit(m, &quest_intelligence::capability(op, quest));
    }
    let quest_report = matches!((group, op), ("progress" | "quest", "report"));
    let explain_quest = if (group, op) == ("quest", "explain") {
        Some(
            val(args, "selector")
                .and_then(|value| value.parse::<u32>().ok())
                .filter(|value| *value != 0)
                .context("invalid_arguments")?,
        )
    } else {
        None
    };
    let evidence_view = matches!(
        (group, op),
        ("facing" | "scheduler" | "watchdog", _)
            | (
                "navigation",
                "failures" | "explain" | "surfaces" | "alternatives"
            )
            | (
                "movement",
                "explain"
                    | "continuity"
                    | "reconciliation"
                    | "stalls"
                    | "quality"
                    | "transitions"
                    | "turns"
                    | "terrain"
                    | "interruptions"
            )
    );
    let evidence_id = if matches!(
        (group, op),
        (
            "facing" | "navigation" | "movement" | "equipment",
            "explain"
        )
    ) {
        Some(
            val(args, "selector")
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|value| *value != 0)
                .context("invalid_arguments")?,
        )
    } else {
        None
    };
    let capture = (group, op) == ("debug", "capture");
    let poll_override = val(m, "poll-ms")
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|_| anyhow::anyhow!("invalid_arguments"))?;
    let profile = val(m, "profile");
    anyhow::ensure!(
        (capture || (profile.is_none() && poll_override.is_none()))
            && profile.is_none_or(|profile| matches!(profile, "low-impact" | "realtime"))
            && poll_override.is_none_or(|ms| (100..=500).contains(&ms)),
        "invalid_arguments"
    );
    let fixed_poll = poll_override.or_else(|| (profile == Some("realtime")).then_some(100));
    // Windows has no operator socket. Only use the file reader for
    // retained evidence. Never turn a live command into a dry run.
    let offline = group == "compare"
        || m.get_flag("offline")
        || val(m, "run").is_some()
        || (cfg!(windows)
            && (evidence_view
                || quest_report
                || explain_quest.is_some()
                || matches!(group, "survival" | "equipment")));
    anyhow::ensure!(!m.get_flag("execute") || typed_debug, "invalid_arguments");
    anyhow::ensure!(
        !(m.get_flag("json") && m.get_flag("jsonl"))
            && !(val(m, "fields").is_some() && val(m, "include").is_some())
            && (val(m, "include").is_none() || (group, op) == ("bot", "snapshot")),
        "invalid_arguments"
    );
    if group == "version" {
        return emit(
            m,
            &json!({"version":env!("CARGO_PKG_VERSION"),"protocol":1}),
        );
    }
    if group == "capabilities" {
        return emit(
            m,
            &json!({
                "format_version":1,"build":env!("CARGO_PKG_VERSION"),
                "commands":GROUPS,"top_level":SIMPLE,"local_ipc":cfg!(unix),
                "generators":world_knowledge_gen::COMMANDS.iter().map(|(name,_)| *name).collect::<Vec<_>>(),
                "macos_service_files":cfg!(target_os="macos"),
                "schemas":["event","movement_step_rejected","bot.snapshot","debug.action_preview","debug.action_run","debug.action_submit"],
                "model_execution":{"worker_policy":"deterministic","live_provider":false},
                "offline_model_action_preview":true,
                "offline_model_action_runner":true,
                "controls":if cfg!(unix) {json!(["pause","resume","auto","manual","quest start","mission cancel"])} else {json!([])},
                "snapshot_diagnostics":["quest search","quest objectives","quest blockers","memory inspect"],
                "not_supported":["start worker","stop worker","edit runtime configuration",
                    "complete policy candidate traces","automatic flight recorder","full runtime replay",
                    "bulk goal submission","arbitrary goal replanning","raw memory store inspection"]
            }),
        );
    }
    if group == "schema" {
        return emit(m, &schemas(selector)?);
    }
    if (group, op) == ("craft", "recipes") {
        let filter = selector.map(str::to_ascii_lowercase);
        let numeric = filter
            .as_deref()
            .and_then(|value| value.parse::<u32>().ok());
        let limit = seconds(m, "limit", 100)?;
        anyhow::ensure!((1..=1000).contains(&limit), "invalid_arguments");
        let rows = wow_policy::gathering::crafting::craft_recipes()
            .iter()
            .filter(|recipe| {
                if let Some(id) = numeric {
                    recipe.spell_id == id || recipe.skill_line == id
                } else {
                    filter
                        .as_ref()
                        .is_none_or(|text| recipe.name.to_ascii_lowercase().contains(text))
                }
            });
        let total = rows.clone().count();
        let data = rows
            .take(limit as usize)
            .map(|recipe| {
                json!({
                    "spell":recipe.spell_id,"name":recipe.name,"profession_skill":recipe.skill_line,
                    "minimum_rank":recipe.min_skill,"output_item":recipe.output_item,
                    "reagents":recipe.reagents,"tools":recipe.tool_items,
                    "tool_categories":recipe.tool_categories,"focus":recipe.spell_focus
                })
            })
            .collect::<Vec<_>>();
        return emit(
            m,
            &json!({"source":"stock_catalog","total":total,"recipes":data}),
        );
    }
    if group == "debug" && matches!(op, "action-preview" | "action-run") {
        return action_preview::run(m, op == "action-run");
    }
    if group == "replay" || (group == "navigation" && op == "replay") {
        return replay::run(m, op);
    }
    if (group, op) == ("performance", "capture")
        && let Some(input) = val(m, "input")
    {
        let path = Path::new(input);
        let value = read_json(&if path.is_dir() {
            path.join("performance.json")
        } else {
            path.to_path_buf()
        })?;
        return emit(m, &value);
    }
    let paths = match val(m, "home") {
        Some(p) => AppPaths::from_root(p),
        None => AppPaths::discover().map_err(anyhow::Error::msg)?,
    };
    if group == "connection" {
        anyhow::ensure!(
            !m.get_flag("dry-run") && !m.get_flag("follow") && val(m, "bot").is_none(),
            "invalid_arguments"
        );
        let lane = selector
            .context("invalid_arguments")?
            .parse::<u64>()
            .context("invalid_arguments")?;
        return connection::status(m, &paths, lane, offline);
    }
    if let Some(operation) = preview_chat {
        anyhow::ensure!(!offline, "invalid_arguments");
        let selector = selector.context("invalid_arguments")?;
        return emit(m, &request(&paths.root, operation, Some(selector))?);
    }
    if group == "log" {
        anyhow::ensure!(
            !offline && !m.get_flag("dry-run") && !m.get_flag("follow"),
            "invalid_arguments"
        );
        let selector = selector.context("invalid_arguments")?;
        let operation = match op {
            "start" | "mark" => {
                let label = val(args, "label");
                anyhow::ensure!(
                    label.is_none_or(wow_control_proto::valid_capture_label),
                    "invalid_arguments"
                );
                if op == "start" {
                    Op::CaptureStart {
                        label: label.map(str::to_owned),
                    }
                } else {
                    Op::CaptureMark {
                        label: label.map(str::to_owned),
                    }
                }
            }
            "status" => Op::CaptureStatus,
            "stop" => Op::CaptureStop,
            _ => bail!("invalid_arguments"),
        };
        let result = request(&paths.root, operation, Some(selector))?;
        return emit(m, &result);
    }
    #[cfg(debug_assertions)]
    if (group, op) == ("debug", "gm-cmd") {
        anyhow::ensure!(
            !offline
                && !m.get_flag("execute")
                && !m.get_flag("follow")
                && val(m, "fields").is_none(),
            "invalid_arguments"
        );
        let selector = selector.context("invalid_arguments")?;
        let command = args
            .get_many::<String>("command")
            .context("invalid_arguments")?
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ");
        anyhow::ensure!(
            wow_policy::chat_commands::debug_chat::valid_gm_command(&command),
            "invalid_arguments"
        );
        if m.get_flag("dry-run") {
            return emit(
                m,
                &json!({"valid": true, "dispatched": false, "command": command}),
            );
        }
        let result = request(&paths.root, Op::DebugGmCommand { command }, Some(selector))?;
        return emit(m, &result);
    }
    if (group, op) == ("debug", "action-submit") {
        return live_action::run(m, &paths, selector, offline, val(args, "action-json"));
    }
    if group == "debug" && live_action::is_alias(op) {
        let action = live_action::alias_action(op, args)?;
        let inline = serde_json::to_string(&action)?;
        return live_action::run(m, &paths, selector, offline, Some(&inline));
    }
    #[cfg(debug_assertions)]
    if (group, op) == ("debug", "chat-say") {
        anyhow::ensure!(
            !offline
                && !m.get_flag("execute")
                && !m.get_flag("follow")
                && val(m, "fields").is_none(),
            "invalid_arguments"
        );
        let selector = selector.context("invalid_arguments")?;
        let text = need(args, "text")?;
        anyhow::ensure!(
            wow_policy::chat_commands::debug_chat::valid_text(text),
            "invalid_arguments"
        );
        if m.get_flag("dry-run") {
            return emit(
                m,
                &json!({"valid": true, "dispatched": false, "text": text}),
            );
        }
        let result = request(
            &paths.root,
            Op::DebugChatSay {
                text: text.to_owned(),
            },
            Some(selector),
        )?;
        return emit(m, &result);
    }
    if group == "debug" && matches!(op, "action-status" | "action-history") {
        anyhow::ensure!(!offline && !m.get_flag("dry-run"), "invalid_arguments");
        let operation = if op == "action-status" {
            Op::ActionStatus {
                request_id: need(args, "request-id")?.parse()?,
            }
        } else {
            let limit = val(m, "limit").unwrap_or("20").parse()?;
            anyhow::ensure!((1..=256).contains(&limit), "invalid_arguments");
            Op::ActionHistory { limit }
        };
        return emit(m, &request(&paths.root, operation, selector)?);
    }

    if group == "config" && matches!(op, "validate" | "diff") {
        anyhow::ensure!(op != "diff" || !offline, "invalid_arguments");
        let (cfg, ignored) = wow_infra::config::source::load_toml_with_notices(need(m, "config")?)
            .context("invalid TOML configuration or roster")?;
        let file = json!({
            "worker_queue":cfg.runtime.worker_queue,
            "handshake_timeout_ms":cfg.runtime.handshake_timeout_ms,
            "tuning":cfg.runtime.runtime_tuning,
        });
        if op == "validate" {
            return emit(
                m,
                &json!({"valid":true,"format_version":1,"tuning":file["tuning"],
                    "worker_queue":file["worker_queue"],"handshake_timeout_ms":file["handshake_timeout_ms"],
                    "listener_binds":{"worker":cfg.runtime.control_bind,"auth":cfg.proxy.auth_bind,
                        "world":cfg.proxy.world_bind,"transparent_world":cfg.proxy.transparent_world_bind},
                    "ignored_runtime_tuning":ignored}),
            );
        }
        let status = request(&paths.root, Op::Status, None)?;
        let live = status
            .get("config")
            .context("live configuration required")?;
        anyhow::ensure!(
            live["worker_queue"].is_u64()
                && live["handshake_timeout_ms"].is_u64()
                && live["tuning"].is_object(),
            "invalid_operator_reply"
        );
        let comparison = compare_effective_config(live, &file, &ignored);
        return emit(m, &comparison);
    }
    let action = match (group, op) {
        ("bot", "pause") => Some(Op::Pause),
        ("bot", "resume") => Some(Op::Resume),
        ("bot", "auto") => Some(Op::Auto),
        ("bot", "manual") => Some(Op::Manual),
        ("quest", "start") => Some(Op::Quest),
        ("mission", "cancel") => Some(Op::Clear),
        _ => None,
    };
    if let Some(action) = action {
        anyhow::ensure!(
            !offline && selector.is_some() && val(m, "fields").is_none(),
            "invalid_arguments"
        );
        if m.get_flag("dry-run") {
            return emit(
                m,
                &json!({"dry_run":true,"operation":action,"lane":request(&paths.root,Op::Status,selector)?["lane"]}),
            );
        }
        return emit(m, &request(&paths.root, action, selector)?);
    }
    anyhow::ensure!(!m.get_flag("dry-run"), "invalid_arguments");
    let status = if offline {
        Value::Null
    } else {
        request(&paths.root, Op::Status, selector)?
    };
    if group == "config" {
        return emit(
            m,
            status
                .get("config")
                .context("live configuration required")?,
        );
    }
    let read_snapshot = |lane: u64| read_snapshot(&paths, lane);
    if matches!(group, "status" | "health" | "doctor") || (group == "bot" && op == "list") {
        let mut lanes = Vec::new();
        for id in status["lanes"]
            .as_array()
            .context("live supervisor required")?
        {
            if selector.is_some() && status["lane"] != *id {
                continue;
            }
            let snap = read_snapshot(id.as_u64().context("invalid lane")?)
                .ok()
                .filter(|s| s["run_id"] == status["run_id"])
                .unwrap_or_default();
            let age = snapshot_age(&snap["unix_ms"]);
            let pause_command_route = status["pause_command_routes"]
                .as_array()
                .and_then(|routes| routes.iter().find(|route| route["lane"] == *id))
                .and_then(|route| route["state"].as_str());
            lanes.push(json!({"lane":id,"pause_command_route":pause_command_route,"age_ms":age,"stale":age.is_none_or(|a|a>2000),"last_in_world":snap["in_world"],"dropped_records":snap["dropped_records"],"pause":snap["pause"],"activation":snap["activation"]}));
        }
        return emit(
            m,
            &json!({"run_id":status["run_id"],"pid":status["pid"],"lanes":lanes}),
        );
    }
    let lane = if offline {
        selector
            .context("offline queries require a numeric positional selector or --lane")?
            .parse()?
    } else {
        status["lane"]
            .as_u64()
            .context("select a positional bot/lane, --bot or --lane")?
    };
    let run = val(m, "run").or(status["run_id"].as_str());
    if matches!(group, "diagnose" | "compare") {
        anyhow::ensure!(
            !m.get_flag("follow")
                && ["since", "limit", "category", "level", "type"]
                    .iter()
                    .all(|key| val(m, key).is_none()),
            "invalid_arguments"
        );
        if group == "compare" {
            anyhow::ensure!(run.is_none(), "invalid_arguments");
            let earlier = val(g, "before-home").map(AppPaths::from_root);
            let before = diagnosis::report(
                earlier.as_ref().unwrap_or(&paths),
                lane,
                Some(need(g, "before")?),
            )?;
            let after = diagnosis::report(&paths, lane, Some(need(g, "after")?))?;
            return emit(m, &diagnosis::compare(before, after));
        }
        return emit(m, &diagnosis::report(&paths, lane, run)?);
    }
    let mut snap = if capture {
        Value::Null
    } else {
        snapshot_for_run(&paths, lane, run, offline)
    };
    let equipment = (group == "equipment" && op != "history")
        .then(|| equipment_view(&snap["equipment_policy"], op, evidence_id));
    if let Some(data) = equipment
        .or_else(|| restoration_snapshot_view(&snap, group, op))
        .or_else(|| combat_diagnostics::view(&snap, group, op))
    {
        anyhow::ensure!(!snap.is_null(), "snapshot_unavailable");
        return emit(
            m,
            &json!({
                "lane":lane,"run_id":snap["run_id"],"unix_ms":snap["unix_ms"],
                "age_ms":snap["age_ms"],"stale":snap["stale"],"offline":snap["offline"],
                "evidence":if combat_diagnostics::has_evidence(&data) {"recorded"} else {"not_recorded"},
                "data":data,
            }),
        );
    }
    if group == "survival"
        && matches!(
            op,
            "status" | "threats" | "explain" | "escape-routes" | "flee" | "recovery" | "pet"
        )
    {
        return emit(m, &events::survival_view(&snap, op, lane, run, offline));
    }
    let view = match (group, op) {
        ("bot", "snapshot") => Some(""),
        ("bot", "status") => Some(""),
        ("navigation", "status") => Some("navigation"),
        ("navigation", "geometry") => Some("navigation.geometry"),
        ("navigation", "route") => Some("navigation.route"),
        ("navigation", "waypoints") => Some("navigation.route.waypoints"),
        ("character", "status") => Some("character"),
        ("character", "position") => Some("position"),
        ("character", _) => Some(op),
        ("mission", "current") => Some("mission"),
        ("decision", "current") => Some("decision"),
        ("combat", "status") => Some("combat"),
        ("combat", "encounter") => Some("survival"),
        ("combat", "attackers") => Some("survival.attackers"),
        ("combat", "pet") => Some("combat.pet"),
        ("death", "status") => Some("death"),
        ("death", "corpse") => Some("death.corpse"),
        ("quest", "available") => Some("quest.available"),
        ("quest", "priorities" | "explain" | "turn-ins" | "plan" | "report" | "candidates") => None,
        ("quest", _) => Some("quest"),
        ("world", "nearby") => Some("world.nearby"),
        ("world", _) => Some("world"),
        ("test", _) => Some(""),
        _ => None,
    };
    if let Some(key) = view {
        if snap.is_null() {
            bail!("snapshot_unavailable")
        }
        if group == "test" {
            let expected: Value = serde_json::from_str(need(m, "expect")?)?;
            for (key, value) in expected.as_object().context("expected object required")? {
                if field(&snap, key)? != value {
                    bail!("assertion_failed")
                }
            }
            return emit(m, &json!({"passed":true,"age_ms":snap["age_ms"]}));
        }
        if (group, op) == ("bot", "status") {
            return emit(
                m,
                &json!({"format_version":1,"lane":lane,"run_id":snap["run_id"],
                "unix_ms":snap["unix_ms"],"stale":snap["stale"],"age_ms":snap["age_ms"],
                "offline":snap["offline"],"in_world":snap["in_world"],"pause":snap["pause"],
                "activation":snap["activation"],"dropped_records":snap["dropped_records"]}),
            );
        }
        if key.is_empty() {
            return emit(m, &snap);
        }
        let root = if group == "character" && key == op && op != "position" {
            &snap["character"]
        } else {
            &snap
        };
        return emit(
            m,
            &json!({"lane":lane,"run_id":snap["run_id"],"unix_ms":snap["unix_ms"],"stale":snap["stale"],"data":field(root,key)?}),
        );
    }
    let mut history = events::History::default();
    let limit = val(m, "limit").unwrap_or("200").parse::<usize>()?;
    anyhow::ensure!((1..=10000).contains(&limit), "invalid limit");
    let timeout = seconds(m, "timeout", if op == "wait" { 30 } else { 0 })?;
    anyhow::ensure!(
        !(capture && val(m, "timeout").is_some() && val(m, "duration").is_some()),
        "invalid_arguments"
    );
    let duration = seconds(
        m,
        "duration",
        if capture && timeout == 0 { 30 } else { timeout },
    )?;
    anyhow::ensure!(
        (capture && duration > 0) || (!capture && val(m, "duration").is_none()),
        "invalid_arguments"
    );
    let start = Instant::now();
    let since = if val(m, "since").is_some() {
        now().saturating_sub(seconds(m, "since", 0)? * 1000)
    } else if op == "wait" {
        now()
    } else {
        0
    };
    if let Some(categories) = val(m, "category") {
        anyhow::ensure!(
            categories
                .split(',')
                .all(|category| DiagnosticStream::WORKER
                    .into_iter()
                    .chain(DiagnosticStream::PROXY)
                    .any(|stream| stream.directory() == category)),
            "invalid_arguments"
        );
    }
    if let Some(levels) = val(m, "level") {
        anyhow::ensure!(
            levels
                .split(',')
                .all(|level| matches!(level, "warning" | "error")),
            "invalid_arguments"
        );
    }
    let kind_filter = val(m, "type").map(|name| match name {
        "navigation.step_rejected" | "movement.step_rejected" => "movement_step_rejected",
        "navigation.route_rejected" => "movement_route_rejected",
        name => name,
    });
    let mut initial = true;
    let mut selected_run = run.map(String::from);
    let follow = m.get_flag("follow") || matches!(op, "tail" | "wait" | "watch" | "capture");
    if op == "wait" {
        anyhow::ensure!(kind_filter.is_some() && timeout > 0, "invalid_arguments");
    }
    if matches!(
        (group, op),
        ("debug", "bundle" | "capture") | ("events", "export") | ("navigation", "export")
    ) {
        anyhow::ensure!(val(m, "fields").is_none(), "invalid_arguments");
        need(m, "output")?;
    }
    let mut retained = RetainedHistory::default();
    let mut poll_ms = 100;
    let mut empty_polls = 0u8;
    let mut polls = 0u64;
    let mut previous_quality = history.quality();
    loop {
        let capture_complete = capture && start.elapsed() >= Duration::from_secs(duration);
        polls += 1;
        let mut batch = if matches!(
            (group, op),
            (
                "movement",
                "stuck" | "progress" | "quality" | "turns" | "transitions"
            ) | ("metrics" | "performance" | "why", _)
                | ("events", "count")
                | (_, "explain")
        ) {
            history.read_movement(&paths.logs, lane, selected_run.as_deref())?
        } else {
            history.read(&paths.logs, lane, selected_run.as_deref())?
        };
        if selected_run.is_none() {
            selected_run = batch
                .last()
                .and_then(|v| v["run_id"].as_str())
                .map(String::from);
            if selected_run
                .as_deref()
                .is_some_and(|id| snap["run_id"] != id)
            {
                snap = Value::Null;
            }
        }
        let received = !batch.is_empty();
        if !capture && follow && !offline && !initial {
            snap = snapshot_for_run(&paths, lane, selected_run.as_deref(), false);
        }
        batch.retain(|v| {
            let t = v["record_type"].as_str().unwrap_or_default();
            let stream = v["stream"].as_str().unwrap_or_default();
            v["run_id"].as_str() == selected_run.as_deref()
                && v["unix_ms"].as_u64().is_some_and(|ts| ts >= since)
                && kind_filter.is_none_or(|name| name == t)
                && val(m, "level").is_none_or(|levels| {
                    let level = events::level(v);
                    levels.split(',').any(|requested| Some(requested) == level)
                })
                && val(m, "category").is_none_or(|c| c.split(',').any(|name| name == stream))
                && match (group, op) {
                    _ if evidence_view => {
                        events::matches_operational_evidence(v, group, op, evidence_id)
                    }
                    ("debug", "errors") | ("decision", "rejected") => events::failure(v),
                    ("navigation", _) => stream == "navigation",
                    ("movement", _) => stream.contains("movement") || stream == "navigation",
                    _ if quest_report => quest_intelligence::progress_record(v),
                    ("quest", "priorities" | "plan" | "candidates") => {
                        stream == "transitions" && t == "quest_work_selected"
                    }
                    ("quest", "turn-ins") => {
                        stream == "transitions"
                            && (t == "quest_turn_in_result"
                                || (t == "quest_work_selected" && v["kind"] == "turn_in"))
                    }
                    ("quest", "explain") => {
                        stream == "transitions"
                            && matches!(t, "quest_work_selected" | "quest_turn_in_result")
                            && (v["quest"].as_u64() == explain_quest.map(u64::from)
                                || v["alternatives"].as_array().is_some_and(|alternatives| {
                                    alternatives.iter().any(|entry| {
                                        entry["quest"].as_u64() == explain_quest.map(u64::from)
                                    })
                                }))
                    }
                    ("mission", "history") => t.contains("mission") || t.contains("scheduler"),
                    ("equipment", "history") => {
                        stream == "transitions"
                            && matches!(
                                t,
                                "equipment_selected"
                                    | "equipment_purchase_selected"
                                    | "equipment_observed"
                            )
                    }
                    ("decision", "history") => stream == "transitions",
                    ("survival", "decisions") => events::survival_decision_record(v),
                    ("death", "history") => t.starts_with("death_"),
                    ("combat", "history") => t.contains("combat") || t.contains("action"),
                    ("talents", "history") => stream == "transitions" && t == "talent_progression",
                    ("training", "history") => {
                        t.starts_with("trainer_") || t.starts_with("training_")
                    }
                    _ => true,
                }
        });
        // Finish a capture only after its final scan. An operator's observation
        // deadline bounds this CLI invocation, not any worker action.
        let complete = if capture {
            capture_complete
        } else {
            timeout > 0 && start.elapsed() >= Duration::from_secs(timeout)
        };
        if op == "wait" {
            if let Some(event) = batch.first() {
                return emit(m, event);
            }
        } else if op == "tail" || (follow && op == "query") {
            let skipped = if initial {
                batch.len().saturating_sub(limit)
            } else {
                0
            };
            history.truncated |= skipped > 0;
            let quality = history.quality();
            if quality != previous_quality {
                eprintln!(
                    "{}",
                    json!({"format_version":1,"type":"diagnostic_quality","quality":quality})
                );
                previous_quality = quality;
            }
            for event in batch.iter().skip(skipped) {
                emit(m, event)?
            }
        } else {
            if !batch.is_empty() {
                history.truncated |= retained.merge(batch, limit, HISTORY_OUTPUT_BUDGET)?;
            }
            if !capture || complete {
                let rows: Vec<_> = if matches!((group, op), ("debug", "bundle" | "capture")) {
                    retained
                        .entries
                        .drain(..)
                        .map(|entry| entry.value)
                        .collect()
                } else {
                    retained
                        .entries
                        .iter()
                        .map(|entry| entry.value.clone())
                        .collect()
                };
                let stats = || events::summary(&rows);
                let active_movement = snap["navigation"]["movement"]["id"].as_u64();
                let quality = history.quality();
                match (group, op) {
                    ("debug", "bundle" | "capture") if op == "bundle" || complete => {
                        let path = Path::new(need(m, "output")?);
                        create_bundle_dir(path)?;
                        for (file, data) in [
                            (
                                "manifest.json",
                                json!({"format_version":1,"build":env!("CARGO_PKG_VERSION"),
                            "projection":"metadata_only","records":rows.len()}),
                            ),
                            ("summary.json", events::shareable_summary(&rows)),
                            ("quality.json", quality),
                        ] {
                            save(&path.join(file), &serde_json::to_vec_pretty(&data)?)?;
                        }
                        let mut event_file =
                            std::io::BufWriter::new(create_output(&path.join("events.jsonl"))?);
                        for row in &rows {
                            serde_json::to_writer(&mut event_file, &events::shareable_record(row))?;
                            event_file.write_all(b"\n")?;
                        }
                        event_file.flush()?;
                        let mut report = json!({"saved":true,"records":rows.len()});
                        if capture {
                            report["capture_performance"] = json!({
                                "polls":polls,"snapshot_reads":0,"history_merges":retained.merges,
                                "files_opened":history.files_opened,"record_bytes_parsed":history.record_bytes_parsed,
                                "event_size_measurements":retained.measured,"retained_bytes":retained.bytes,
                                "elapsed_ms":start.elapsed().as_millis(),
                                "completion_delay_ms":start.elapsed().saturating_sub(Duration::from_secs(duration)).as_millis(),
                            });
                            save(
                                &path.join("performance.json"),
                                &serde_json::to_vec_pretty(&report["capture_performance"])?,
                            )?;
                        }
                        return emit(m, &report);
                    }
                    ("equipment", "history") | ("talents", "history") => {
                        return emit(
                            m,
                            &json!({"lane":lane,"run_id":selected_run,"data":rows,"quality":quality}),
                        );
                    }
                    ("debug", "capture") => {}
                    ("navigation", "export") => return replay::export(m, &rows),
                    ("events", "export") => {
                        save(Path::new(need(m, "output")?), &lines(&rows)?)?;
                        return emit(m, &json!({"records":rows.len()}));
                    }
                    ("movement", "progress" | "stuck") => emit(
                        m,
                        &json!({"metrics":stats(),"quality":quality,"run_id":selected_run,
                        "navigation":events::navigation_evidence(&rows,active_movement)}),
                    )?,
                    ("performance", _) => {
                        let selected = performance::read(&rows, op);
                        emit(
                            m,
                            &json!({"performance":selected,"run_id":selected_run,"lane":lane,"quality":quality}),
                        )?;
                    }
                    ("metrics", _) | ("events", "count") => emit(
                        m,
                        &json!({"metrics":stats(),"quality":quality,"run_id":selected_run}),
                    )?,
                    _ if quest_report => {
                        return emit(
                            m,
                            &quest_intelligence::progress(
                                &rows,
                                lane,
                                selected_run.as_deref(),
                                (val(m, "since").is_some()).then_some(since),
                                quality,
                                ["type", "level", "category"]
                                    .into_iter()
                                    .all(|key| val(m, key).is_none()),
                            ),
                        );
                    }
                    ("quest", "candidates") => {
                        return emit(
                            m,
                            &quest_intelligence::candidates(
                                &rows,
                                lane,
                                selected_run.as_deref(),
                                quality,
                            ),
                        );
                    }
                    ("quest", "priorities" | "explain" | "turn-ins" | "plan") => {
                        return emit(
                            m,
                            &events::quest_work_view(
                                &rows,
                                op,
                                explain_quest,
                                lane,
                                selected_run.as_deref(),
                                quality,
                            ),
                        );
                    }
                    _ if evidence_view => {
                        return emit(
                            m,
                            &events::operational_evidence(
                                &rows,
                                group,
                                op,
                                evidence_id,
                                lane,
                                selected_run.as_deref(),
                                quality,
                            ),
                        );
                    }
                    ("survival", "decisions") => {
                        let data = rows
                            .iter()
                            .map(events::project_survival_decision)
                            .collect::<Vec<_>>();
                        return emit(
                            m,
                            &json!({"lane":lane,"run_id":selected_run,"scope":"retained_survival_decision_evidence",
                            "data":data,"evidence":if data.is_empty() {"not_observed"} else {"recorded"},
                            "safety_conclusion":Value::Null,"quality":quality}),
                        );
                    }
                    ("why", _) | (_, "explain") => {
                        return emit(
                            m,
                            &json!({"mission":snap["mission"],"decision":snap["decision"],"in_world":snap["in_world"],"stale":snap["stale"],"pause":snap["pause"],"movement":snap["navigation"]["movement"],"evidence":stats(),"quality":quality,"navigation":events::navigation_evidence(&rows,active_movement),
                        "confidence":if snap.is_null() && rows.is_empty() { "insufficient_evidence" } else { "recorded_evidence_only" },
                        "status":why_status(&snap,&rows,lane,selected_run.as_deref())}),
                        );
                    }
                    _ => {
                        if m.get_flag("jsonl") {
                            eprintln!(
                                "{}",
                                json!({"format_version":1,"type":"diagnostic_quality","quality":quality})
                            );
                            for e in &rows {
                                emit(m, e)?
                            }
                        } else {
                            emit(m, &json!({"events":rows,"quality":quality}))?
                        }
                        return Ok(());
                    }
                }
            }
        }
        if !follow {
            return Ok(());
        }
        if complete {
            if op == "wait" {
                bail!("timeout");
            }
            return Ok(());
        }
        initial = false;
        let sleep = if capture {
            empty_polls = if received {
                0
            } else {
                empty_polls.saturating_add(1)
            };
            poll_ms = capture_poll(poll_ms, empty_polls, fixed_poll);
            Duration::from_millis(poll_ms)
                .min(Duration::from_secs(duration).saturating_sub(start.elapsed()))
        } else {
            Duration::from_millis(if op == "watch" { 1000 } else { 100 })
        };
        let sleep = if !capture && timeout > 0 {
            sleep.min(Duration::from_secs(timeout).saturating_sub(start.elapsed()))
        } else {
            sleep
        };
        std::thread::sleep(sleep);
    }
}
const HISTORY_OUTPUT_BUDGET: usize = 8 * 1024 * 1024;

fn capture_poll(previous: u64, empty_polls: u8, fixed: Option<u64>) -> u64 {
    fixed.unwrap_or_else(|| {
        if empty_polls < 2 {
            100
        } else {
            (previous + 100).min(500)
        }
    })
}

struct RetainedEvent {
    value: Value,
    key: (Option<u64>, u64),
    bytes: usize,
}

#[derive(Default)]
struct RetainedHistory {
    entries: std::collections::VecDeque<RetainedEvent>,
    bytes: usize,
    measured: u64,
    merges: u64,
}

impl RetainedHistory {
    fn merge(&mut self, batch: Vec<Value>, max_rows: usize, max_bytes: usize) -> Result<bool> {
        self.merges += 1;
        let mut incoming = std::collections::VecDeque::with_capacity(batch.len());
        let mut scratch = Vec::new();
        for value in batch {
            scratch.clear();
            serde_json::to_writer(&mut scratch, &value)?;
            let bytes = scratch.len() + 1;
            let key = (value["unix_ms"].as_u64(), self.measured);
            self.measured += 1;
            self.bytes += bytes;
            incoming.push_back(RetainedEvent { value, key, bytes });
        }
        if !incoming.iter().map(|event| event.key).is_sorted() {
            incoming
                .make_contiguous()
                .sort_unstable_by_key(|event| event.key);
        }
        if matches!((self.entries.back(), incoming.front()), (Some(last), Some(first)) if last.key > first.key)
        {
            let mut old = std::mem::take(&mut self.entries);
            let mut merged = std::collections::VecDeque::with_capacity(old.len() + incoming.len());
            while let (Some(left), Some(right)) = (old.front(), incoming.front()) {
                let source = if left.key <= right.key {
                    &mut old
                } else {
                    &mut incoming
                };
                merged.push_back(source.pop_front().unwrap());
            }
            merged.append(&mut old);
            self.entries = merged;
        }
        self.entries.append(&mut incoming);
        let mut truncated = false;
        while self.entries.len() > max_rows || self.bytes > max_bytes {
            if let Some(event) = self.entries.pop_front() {
                self.bytes -= event.bytes;
                truncated = true;
            }
        }
        Ok(truncated)
    }
}

fn lines(rows: &[Value]) -> Result<Vec<u8>> {
    let mut bytes = vec![];
    for row in rows {
        serde_json::to_writer(&mut bytes, row)?;
        bytes.push(b'\n');
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_one_unambiguous_selector_and_treats_lane_as_numeric() {
        assert_eq!(
            resolve_selector(Some("bot"), None, None).unwrap(),
            Some("bot")
        );
        assert_eq!(
            resolve_selector(None, Some("bot"), None).unwrap(),
            Some("bot")
        );
        assert_eq!(resolve_selector(None, None, Some("7")).unwrap(), Some("7"));
        assert_eq!(
            resolve_selector(Some("7"), Some("7"), Some("7")).unwrap(),
            Some("7")
        );
        assert_eq!(resolve_selector(None, None, None).unwrap(), None);
        assert_eq!(
            resolve_selector(Some("7"), Some("8"), None)
                .unwrap_err()
                .to_string(),
            "conflicting_selectors"
        );
        assert_eq!(
            resolve_selector(None, Some("7"), Some("8"))
                .unwrap_err()
                .to_string(),
            "conflicting_selectors"
        );
        assert_eq!(
            resolve_selector(None, None, Some("bot"))
                .unwrap_err()
                .to_string(),
            "invalid_lane_selector"
        );
        let invalid = cli()
            .try_get_matches_from(["wowctl", "debug", "sit", "--lane", "bot", "--execute"])
            .unwrap();
        assert_eq!(
            execute(&invalid).unwrap_err().to_string(),
            "invalid_lane_selector"
        );
    }

    #[test]
    fn control_aliases_require_execution_and_match_closed_actions() {
        for (name, payload, expected) in [
            ("hold", Some("15"), json!({"type":"hold","seconds":15})),
            ("sit", None, json!({"type":"posture","posture":"sit"})),
            ("stand", None, json!({"type":"posture","posture":"stand"})),
            ("replan-route", None, json!({"type":"replan_route"})),
        ] {
            let mut argv = vec!["wowctl", "debug", name, "1"];
            argv.extend(payload);
            let missing_execute = cli().try_get_matches_from(&argv).unwrap();
            assert_eq!(
                execute(&missing_execute).unwrap_err().to_string(),
                "invalid_arguments"
            );
            argv.push("--execute");
            let parsed = cli().try_get_matches_from(&argv).unwrap();
            let action = live_action::alias_action(
                name,
                parsed
                    .subcommand_matches("debug")
                    .unwrap()
                    .subcommand_matches(name)
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(serde_json::to_value(action).unwrap(), expected);
        }
        for seconds in ["0", "31", "forever"] {
            assert!(
                cli()
                    .try_get_matches_from(["wowctl", "debug", "hold", "1", seconds, "--execute"])
                    .is_err()
            );
        }
        assert!(
            cli()
                .try_get_matches_from([
                    "wowctl",
                    "debug",
                    "follow-selected-group-member",
                    "1",
                    "123",
                    "--execute"
                ])
                .is_err()
        );
    }

    #[test]
    fn why_reports_historical_wait_without_inventing_current_reason() {
        let snap = json!({"unix_ms":200,"age_ms":1,"decision":{"last_wait_recorded":false}});
        let rows = [
            json!({"stream":"transitions","record_type":"scheduler_waiting","lane":1,"run_id":"run","unix_ms":100,"category":"cooldown","mission_id":5}),
            json!({"stream":"transitions","record_type":"scheduler_waiting","lane":2,"run_id":"run","unix_ms":110,"category":"quest"}),
            json!({"stream":"transitions","record_type":"scheduler_waiting","lane":1,"run_id":"other","unix_ms":120,"category":"combat"}),
        ];
        let result = why_status(&snap, &rows, 1, Some("run"));
        assert_eq!(result["last_recorded_wait"]["category"], "cooldown");
        assert_eq!(
            result["last_recorded_wait"]["scope"],
            "historical_lane_run_record"
        );
        assert!(result["snapshot_wait_category"].is_null());
        assert!(result["snapshot_hold_remaining_ms"].is_null());
        let recorded = json!({"stale":true,"decision":{"wait_category":"activation","debug_hold_remaining_ms":1500}});
        let observed = why_status(&recorded, &rows, 1, Some("run"));
        assert_eq!(observed["snapshot_wait_category"], "activation");
        assert_eq!(observed["snapshot_hold_remaining_ms"], 1500);
        assert!(why_status(&Value::Null, &[], 1, Some("run"))["last_recorded_wait"].is_null());
    }

    #[test]
    fn emote_alias_requires_execution_and_accepts_only_domain_names() {
        let args = cli()
            .try_get_matches_from(["wowctl", "debug", "emote", "1", "wave", "--execute"])
            .unwrap();
        let emote = args
            .subcommand_matches("debug")
            .unwrap()
            .subcommand_matches("emote")
            .unwrap();
        assert_eq!(
            emote.get_one::<wow_domain::DebugEmote>("emote"),
            Some(&wow_domain::DebugEmote::Wave)
        );
        assert!(args.get_flag("execute"));
        let missing_execute = cli()
            .try_get_matches_from(["wowctl", "debug", "emote", "1", "wave"])
            .unwrap();
        assert_eq!(
            execute(&missing_execute).unwrap_err().to_string(),
            "invalid_arguments"
        );
        assert!(
            cli()
                .try_get_matches_from([
                    "wowctl",
                    "debug",
                    "emote",
                    "1",
                    "not_an_emote",
                    "--execute"
                ])
                .is_err()
        );
        assert!(
            cli()
                .try_get_matches_from(["wowctl", "debug", "emote", "1", "wave", "bow", "--execute"])
                .is_err()
        );
    }

    #[test]
    fn config_diff_detects_queue_and_timeout_drift_with_identical_tuning() {
        let file = json!({"worker_queue":16,"handshake_timeout_ms":2000,"tuning":{"movement":{}}});
        for (field, changed) in [("worker_queue", 32), ("handshake_timeout_ms", 3000)] {
            let mut live = file.clone();
            live[field] = json!(changed);
            live["not_exposed"] = json!("synthetic-private-property");
            let result = compare_effective_config(&live, &file, &[]);
            assert_eq!(result["matches"], false);
            assert_eq!(result["tuning_matches"], true);
            assert_eq!(result["live_limits"][field], changed);
            assert!(!result.to_string().contains("synthetic-private-property"));
        }
        assert_eq!(compare_effective_config(&file, &file, &[])["matches"], true);
    }

    #[test]
    fn retained_history_matches_stable_recent_suffix_for_late_and_equal_timestamps() {
        let mut history = RetainedHistory::default();
        history
            .merge(
                vec![json!({"unix_ms":10,"v":"first"}), json!({"unix_ms":30})],
                3,
                1024,
            )
            .unwrap();
        assert!(
            history
                .merge(
                    vec![
                        json!({"unix_ms":5}),
                        json!({"unix_ms":10,"v":"second"}),
                        json!({"unix_ms":20})
                    ],
                    3,
                    1024
                )
                .unwrap()
        );
        let rows: Vec<_> = history.entries.iter().map(|row| &row.value).collect();
        assert_eq!(
            rows,
            vec![
                &json!({"unix_ms":10,"v":"second"}),
                &json!({"unix_ms":20}),
                &json!({"unix_ms":30})
            ]
        );
        assert_eq!(history.measured, 5);
        let mut history = RetainedHistory::default();
        assert!(
            history
                .merge(vec![json!("too much"), json!(1), json!(2)], 3, 4)
                .unwrap()
        );
        assert_eq!(history.bytes, 4);
        assert!(
            history
                .merge(vec![json!("oversized newest")], 3, 4)
                .unwrap()
        );
        assert!(history.entries.is_empty());
    }

    #[test]
    fn capture_profiles_back_off_and_reset() {
        assert_eq!(capture_poll(100, 2, None), 200);
        assert_eq!(capture_poll(500, 8, None), 500);
        assert_eq!(capture_poll(500, 0, None), 100);
        assert_eq!(capture_poll(100, 1, Some(250)), 250);
    }
}
