use anyhow::{Context, Result, bail};
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wow_control_proto::{OperatorOperation as Op, OperatorRequest};
use wow_infra::{
    config::data_dir::AppPaths,
    logging::structured::{DiagnosticStream, diagnostic_snapshot_path},
};
mod action_preview;
mod events;
mod live_action;
mod replay;

const GROUPS: &[(&str, &str)] = &[
    ("bot", "list status snapshot pause resume auto manual"),
    ("events", "query tail wait count export"),
    (
        "debug",
        "errors timeline bundle capture explain action-preview action-run action-submit",
    ),
    (
        "navigation",
        "status route waypoints geometry history export replay",
    ),
    ("movement", "progress history stuck"),
    ("metrics", "summary counters watch"),
    ("world", "state nearby"),
    (
        "character",
        "status position inventory equipment spells talents skills professions buffs cooldowns",
    ),
    (
        "quest",
        "list progress available start search objectives blockers",
    ),
    ("memory", "inspect"),
    ("craft", "recipes"),
    ("mission", "current history explain cancel"),
    ("decision", "current history rejected explain"),
    ("combat", "status history encounter attackers pet"),
    ("survival", "status threats explain escape-routes"),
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
    "schema",
    "capabilities",
    "version",
];
fn cli() -> Command {
    let mut app = Command::new("wowctl")
        .about("Local WoW Bot diagnostics. Use --home for detached or historical runs.")
        .subcommand_required(true);
    for (group, ops) in GROUPS {
        let mut cmd = Command::new(*group).subcommand_required(true);
        for op in ops.split_whitespace() {
            let mut subcommand = Command::new(op).arg(Arg::new("selector"));
            if (*group, op) == ("debug", "action-submit") {
                subcommand = subcommand.arg(
                    Arg::new("action-json")
                        .long("action-json")
                        .help("One explicitly typed JSON debug action; use instead of --input"),
                );
            }
            cmd = cmd.subcommand(subcommand);
        }
        app = app.subcommand(cmd);
    }
    for s in SIMPLE {
        app = app.subcommand(Command::new(*s).arg(Arg::new("selector")))
    }
    for (name, hint) in [
        ("home", "Bot data root"),
        ("bot", "Live alias or numeric lane"),
        ("lane", "Numeric lane for offline use"),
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
        ("timeout", "Wait limit in seconds"),
        ("output", "New output file or bundle directory"),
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
        app = app.arg(Arg::new(name).long(name).global(true).help(hint));
    }
    for flag in ["json", "jsonl", "follow", "offline", "dry-run", "execute"] {
        app = app.arg(
            Arg::new(flag)
                .long(flag)
                .global(true)
                .action(ArgAction::SetTrue),
        )
    }
    app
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
    let reply: Value = serde_json::from_reader(conn.take(1024 * 1024))?;
    if let Some(e) = reply.get("error") {
        bail!("{}", e.as_str().unwrap_or("invalid_operator_reply"))
    }
    Ok(reply)
}
#[cfg(not(unix))]
fn request(_: &Path, _: Op, _: Option<&str>) -> Result<Value> {
    bail!("local controls require Unix")
}
fn read_json(path: &Path) -> Result<Value> {
    Ok(serde_json::from_reader(
        fs::File::open(path)?.take(16 * 1024 * 1024),
    )?)
}
fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(bytes)?;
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
    let m = cli().get_matches();
    if let Err(e) = execute(&m) {
        let reason = e.to_string();
        let code = match reason.as_str() {
            "invalid_arguments" | "unknown_schema" => 2,
            "timeout" => 5,
            "supervisor_unavailable" | "unsafe_operator_endpoint" => 3,
            "unknown_lane" | "ambiguous_lane" | "character_unavailable" => 4,
            "snapshot_unavailable" | "field_unavailable" => 6,
            "command_rejected" | "dispatch_unavailable" => 7,
            "assertion_failed" => 9,
            _ => 1,
        };
        eprintln!(
            "{}",
            json!({"ok":false,"format_version":1,"error":{"code":reason,"message":reason},"exit_code":code})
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
    let mut builder = fs::DirBuilder::new();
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
    let (op, args) = g.subcommand().unwrap_or(("", g));
    let selector = val(args, "selector").or(val(m, "bot")).or(val(m, "lane"));
    let offline = m.get_flag("offline") || val(m, "run").is_some();
    anyhow::ensure!(
        !m.get_flag("execute") || (group, op) == ("debug", "action-submit"),
        "invalid_arguments"
    );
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
                "schemas":["event","movement_step_rejected","bot.snapshot","debug.action_preview","debug.action_run","debug.action_submit"],
                "model_execution":{"worker_policy":"deterministic","live_provider":false},
                "offline_model_action_preview":true,
                "offline_model_action_runner":true,
                "controls":["pause","resume","auto","manual","quest start","mission cancel"],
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
    let paths = match val(m, "home") {
        Some(p) => AppPaths::from_root(p),
        None => AppPaths::discover().map_err(anyhow::Error::msg)?,
    };
    if (group, op) == ("debug", "action-submit") {
        return live_action::run(m, &paths, selector, offline, val(args, "action-json"));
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
            lanes.push(json!({"lane":id,"age_ms":age,"stale":age.is_none_or(|a|a>2000),"last_in_world":snap["in_world"],"dropped_records":snap["dropped_records"],"pause":snap["pause"],"activation":snap["activation"]}));
        }
        return emit(
            m,
            &json!({"run_id":status["run_id"],"pid":status["pid"],"lanes":lanes}),
        );
    }
    let lane = if offline {
        selector
            .context("offline queries require --lane")?
            .parse()?
    } else {
        status["lane"].as_u64().context("select --bot or --lane")?
    };
    let run = val(m, "run").or(status["run_id"].as_str());
    let mut snap = snapshot_for_run(&paths, lane, run, offline);
    if let Some(data) = restoration_snapshot_view(&snap, group, op) {
        anyhow::ensure!(!snap.is_null(), "snapshot_unavailable");
        return emit(
            m,
            &json!({
                "lane":lane,"run_id":snap["run_id"],"unix_ms":snap["unix_ms"],
                "age_ms":snap["age_ms"],"stale":snap["stale"],"offline":snap["offline"],
                "evidence":if data.is_null() {"not_recorded"} else {"recorded"},
                "data":data,
            }),
        );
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
        ("combat", "encounter") | ("survival", "status" | "explain") => Some("survival"),
        ("combat", "attackers") | ("survival", "threats") => Some("survival.attackers"),
        ("combat", "pet") => Some("combat.pet"),
        ("survival", "escape-routes") => Some("survival.escape_routes"),
        ("death", "status") => Some("death"),
        ("death", "corpse") => Some("death.corpse"),
        ("quest", "available") => Some("quest.available"),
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
    let timeout = if op == "capture" && timeout == 0 {
        30
    } else {
        timeout
    };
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
    let mut rows = Vec::new();
    let mut previous_quality = history.quality();
    loop {
        let mut batch = history.read(&paths.logs, lane, selected_run.as_deref())?;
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
        if follow && !offline && !initial {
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
                    ("debug", "errors") | ("decision", "rejected") => events::failure(v),
                    ("navigation", _) => stream == "navigation",
                    ("movement", _) => stream.contains("movement") || stream == "navigation",
                    ("mission", "history") => t.contains("mission") || t.contains("scheduler"),
                    ("decision", "history") => stream == "transitions",
                    ("death", "history") => t.starts_with("death_"),
                    ("combat", "history") => t.contains("combat") || t.contains("action"),
                    _ => true,
                }
        });
        // Use one deadline decision per iteration: a capture must never fall
        // through to the generic timeout exit before writing the output bundle.
        let expired = timeout > 0 && start.elapsed() >= Duration::from_secs(timeout);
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
                history.truncated |= merge_history(&mut rows, batch, limit, HISTORY_OUTPUT_BUDGET)?;
            }
            let stats = || events::summary(&rows);
            let active_movement = snap["navigation"]["movement"]["id"].as_u64();
            let quality = history.quality();
            match (group, op) {
                ("debug", "bundle" | "capture") if op == "bundle" || expired => {
                    let path = Path::new(need(m, "output")?);
                    create_bundle_dir(path)?;
                    let projected: Vec<_> = rows.iter().map(events::shareable_record).collect();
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
                    save(&path.join("events.jsonl"), &lines(&projected)?)?;
                    return emit(m, &json!({"saved":true,"records":rows.len()}));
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
                ("metrics", _) | ("events", "count") => emit(
                    m,
                    &json!({"metrics":stats(),"quality":quality,"run_id":selected_run}),
                )?,
                ("why", _) | (_, "explain") => {
                    return emit(
                        m,
                        &json!({"mission":snap["mission"],"decision":snap["decision"],"in_world":snap["in_world"],"stale":snap["stale"],"pause":snap["pause"],"movement":snap["navigation"]["movement"],"evidence":stats(),"quality":quality,"navigation":events::navigation_evidence(&rows,active_movement),
                        "confidence":if snap.is_null() && rows.is_empty() { "insufficient_evidence" } else { "recorded_evidence_only" }}),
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
        if !follow {
            return Ok(());
        }
        if expired {
            if op == "wait" {
                bail!("timeout")
            }
            return Ok(());
        }
        initial = false;
        std::thread::sleep(Duration::from_millis(if op == "watch" {
            1000
        } else {
            100
        }));
    }
}
const HISTORY_OUTPUT_BUDGET: usize = 8 * 1024 * 1024;

fn merge_history(
    rows: &mut Vec<Value>,
    batch: Vec<Value>,
    max_rows: usize,
    max_bytes: usize,
) -> Result<bool> {
    rows.extend(batch);
    // Workers flush different streams independently. Receipt order across
    // scans is not event order, so even a previously sorted batch can be late.
    rows.sort_by_key(|row| row["unix_ms"].as_u64());
    trim_history(rows, max_rows, max_bytes)
}

/// Keep the most recent complete records. The byte limit is on serialized
/// records (including the newline), independently of the row count limit.
fn trim_history(rows: &mut Vec<Value>, max_rows: usize, max_bytes: usize) -> Result<bool> {
    let mut size = 0usize;
    let mut keep = 0usize;
    let mut scratch = Vec::new();
    for row in rows.iter().rev().take(max_rows) {
        scratch.clear();
        serde_json::to_writer(&mut scratch, row)?;
        size = size.saturating_add(scratch.len() + 1);
        if size > max_bytes {
            break;
        }
        keep += 1;
    }
    let remove = rows.len() - keep;
    rows.drain(..remove);
    Ok(remove != 0)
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
    fn retained_history_does_not_evict_new_evidence_for_a_late_flush() {
        let mut rows = vec![json!({"unix_ms":10}), json!({"unix_ms":30})];
        assert!(
            merge_history(
                &mut rows,
                vec![json!({"unix_ms":5}), json!({"unix_ms":20})],
                2,
                1024,
            )
            .unwrap()
        );
        assert_eq!(rows, vec![json!({"unix_ms":20}), json!({"unix_ms":30})]);
    }

    #[test]
    fn capture_budget_keeps_only_complete_recent_rows() {
        let mut rows = vec![json!("too much"), json!(1), json!(2)];
        assert!(trim_history(&mut rows, 3, 4).unwrap());
        assert_eq!(rows, vec![json!(1), json!(2)]);
        assert!(trim_history(&mut rows, 1, 4).unwrap());
        assert_eq!(rows, vec![json!(2)]);
        assert!(!trim_history(&mut rows, 1, 4).unwrap());
    }
}
