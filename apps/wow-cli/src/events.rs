//! Bounded incremental JSONL reader. Partial records remain unread until complete.
use super::*;
use std::{
    collections::BTreeMap,
    fs::{File, Metadata},
    io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom},
};
use wow_domain::LaneId;
use wow_infra::logging::structured::{DiagnosticStream, diagnostic_path};

const WINDOW: u64 = 2 * 1024 * 1024;
const LINE: u64 = 128 * 1024;
// Include the event envelope, not just common sequence/timestamp suffixes.
const ANCHOR: usize = 512;

#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = Option<std::time::SystemTime>;

fn identity(meta: &Metadata) -> FileIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        meta.created().ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Window {
    Raw,
    Movement,
    Summary,
}

pub(crate) fn movement_scope(row: &Value) -> (Option<&str>, Option<u64>, Option<u64>) {
    (
        row["run_id"].as_str(),
        row["lane"].as_u64(),
        row["_summary_worker_epoch"].as_u64(),
    )
}

#[derive(Default)]
struct Cursor {
    identity: Option<FileIdentity>,
    offset: u64,
    head: Vec<u8>,
    anchor: Vec<u8>,
    discarding: bool,
    sequence: Option<(String, u64)>,
    summary_worker_epoch: u64,
    summary_started_run: Option<String>,
    summary_worker_instance: Option<(u64, u64)>,
}

impl Cursor {
    fn bytes_match(file: &mut File, offset: u64, expected: &[u8]) -> std::io::Result<bool> {
        if expected.is_empty() {
            return Ok(true);
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = [0; ANCHOR];
        match file.read_exact(&mut bytes[..expected.len()]) {
            Ok(()) => Ok(&bytes[..expected.len()] == expected),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn anchor_matches(&self, file: &mut File) -> std::io::Result<bool> {
        Ok(Self::bytes_match(file, 0, &self.head)?
            && Self::bytes_match(file, self.offset - self.anchor.len() as u64, &self.anchor)?)
    }

    fn update_anchor(&mut self, reader: &mut BufReader<File>) -> std::io::Result<bool> {
        let len = self.offset.min(ANCHOR as u64) as usize;
        let update = (|| {
            if self.head.len() < len {
                self.head.resize(len, 0);
                reader.seek(SeekFrom::Start(0))?;
                reader.read_exact(&mut self.head)?;
            }
            self.anchor.resize(len, 0);
            reader.seek(SeekFrom::Start(self.offset - len as u64))?;
            reader.read_exact(&mut self.anchor)
        })();
        match update {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
                *self = Self::default();
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }
}

#[derive(Default)]
pub struct History {
    cursors: BTreeMap<&'static str, Cursor>,
    selection: Option<(u64, Option<String>)>,
    pub malformed: u64,
    pub gaps: u64,
    pub truncated: bool,
    pub files_opened: u64,
    pub record_bytes_parsed: u64,
    oversized: u64,
    resets: u64,
    sequence_regressions: u64,
    partial_streams: u8,
    missing_streams: Vec<&'static str>,
}

impl History {
    pub fn quality(&self) -> Value {
        json!({
            "malformed": self.malformed,
            "oversized": self.oversized,
            "sequence_gaps": self.gaps,
            "sequence_regressions": self.sequence_regressions,
            "window_truncated": self.truncated,
            "file_resets": self.resets,
            "partial_streams": self.partial_streams,
            "missing_streams": self.missing_streams,
            "producer_loss_known": false
        })
    }

    pub fn read(&mut self, logs: &Path, lane: u64, run: Option<&str>) -> Result<Vec<Value>> {
        self.read_window(logs, lane, run, Window::Raw)
    }

    pub fn read_movement(
        &mut self,
        logs: &Path,
        lane: u64,
        run: Option<&str>,
    ) -> Result<Vec<Value>> {
        self.read_window(logs, lane, run, Window::Movement)
    }

    pub fn read_summary(
        &mut self,
        logs: &Path,
        lane: u64,
        run: Option<&str>,
    ) -> Result<Vec<Value>> {
        self.read_window(logs, lane, run, Window::Summary)
    }

    fn read_window(
        &mut self,
        logs: &Path,
        lane: u64,
        run: Option<&str>,
        mode: Window,
    ) -> Result<Vec<Value>> {
        let summary = mode == Window::Summary;
        if let Some((previous_lane, previous_run)) = &self.selection
            && (*previous_lane != lane
                || (previous_run.is_some() && previous_run.as_deref() != run))
        {
            *self = Self::default();
        }
        self.selection = Some((lane, run.map(str::to_owned)));
        self.partial_streams = 0;
        self.missing_streams.clear();
        let mut events = Vec::new();
        for stream in DiagnosticStream::WORKER
            .into_iter()
            .chain(DiagnosticStream::PROXY)
        {
            let name = stream.directory();
            let path = diagnostic_path(logs, stream, LaneId(lane));
            let mut file = match File::open(path) {
                Ok(f) => {
                    self.files_opened += 1;
                    f
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.missing_streams.push(name);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let metadata = file.metadata()?;
            let id = identity(&metadata);
            let size = metadata.len();
            let cursor = self.cursors.entry(name).or_default();
            if cursor.identity.as_ref().is_some_and(|prior| prior != &id)
                || cursor.offset > size
                || !cursor.anchor_matches(&mut file)?
            {
                *cursor = Cursor {
                    summary_worker_epoch: cursor.summary_worker_epoch + 1,
                    ..Cursor::default()
                };
                self.resets += 1;
            }
            cursor.identity = Some(id);
            let mut reader = BufReader::new(file);
            // One-shot summaries discard state changes after checking sequence continuity.
            let window = if summary && name == "transitions" {
                16 * 1024 * 1024
            } else {
                WINDOW
            };
            if size - cursor.offset > window {
                cursor.sequence = None;
                cursor.summary_worker_epoch += 1;
                cursor.summary_started_run = None;
                cursor.summary_worker_instance = None;
                cursor.offset = size - window;
                reader.seek(SeekFrom::Start(cursor.offset - 1))?;
                let mut previous = [0];
                reader.read_exact(&mut previous)?;
                cursor.discarding = previous[0] != b'\n';
                self.truncated = true;
            }
            reader.seek(SeekFrom::Start(cursor.offset))?;
            let mut line = Vec::new();
            while cursor.offset < size {
                let limit = LINE.min(size - cursor.offset);
                let mut chunk = (&mut reader).take(limit);
                if cursor.discarding {
                    // For a known oversized or clipped line, consume bounded chunks
                    // until a newline. Never allocate its discarded bytes.
                    let count = chunk.skip_until(b'\n')?;
                    if count == 0 {
                        break;
                    }
                    cursor.offset += count as u64;
                    // skip_until does not tell us which delimiter ended the read.
                    reader.seek(SeekFrom::Start(cursor.offset - 1))?;
                    let mut previous = [0];
                    reader.read_exact(&mut previous)?;
                    cursor.discarding = previous[0] != b'\n';
                    continue;
                }
                line.clear();
                let count = chunk.read_until(b'\n', &mut line)? as u64;
                if !line.ends_with(b"\n") {
                    if count == LINE {
                        self.oversized += 1;
                        cursor.offset += count;
                        cursor.discarding = true;
                        continue;
                    }
                    self.partial_streams += u8::from(count > 0);
                    break;
                }
                cursor.offset += count;
                self.record_bytes_parsed += count;
                let Ok(mut v) = serde_json::from_slice::<Value>(&line) else {
                    self.malformed += 1;
                    continue;
                };
                let (Some(record_run), Some(seq), Some(_), Some(_)) = (
                    v["run_id"].as_str(),
                    v["sequence"].as_u64().filter(|s| *s != 0),
                    v["unix_ms"].as_u64(),
                    v["record_type"].as_str(),
                ) else {
                    self.malformed += 1;
                    continue;
                };
                if v["format_version"] != 1 || v["lane"] != lane {
                    self.malformed += 1;
                    continue;
                }
                // Each producer starts its own sequence in the append-only file.
                // Attribute steps before filtering or timestamp sorting.
                if v["record_type"] == "run_started" {
                    cursor.sequence = None;
                    cursor.summary_worker_epoch += 1;
                    cursor.summary_started_run = Some(record_run.to_owned());
                    cursor.summary_worker_instance = v["process_id"]
                        .as_u64()
                        .zip(v["worker_generation"].as_u64());
                }
                if run.is_some_and(|r| r != record_run) {
                    continue;
                }
                match &mut cursor.sequence {
                    Some((prior_run, prior)) if prior_run == record_run => {
                        if seq <= *prior {
                            self.sequence_regressions += 1;
                        } else {
                            self.gaps += seq - *prior - 1;
                            *prior = seq;
                        }
                    }
                    _ => cursor.sequence = Some((record_run.to_owned(), seq)),
                }
                if summary
                    && matches!(
                        v["record_type"].as_str(),
                        Some("authoritative_state_changed" | "movement_prediction_reduced")
                    )
                {
                    continue;
                }
                // Keep file-local epochs internal to aggregate views. A clipped
                // prefix cannot inherit the identity of a subsequent start.
                if mode == Window::Movement
                    && matches!(
                        v["record_type"].as_str(),
                        Some("movement_step_selected" | "movement_step_rejected")
                    )
                {
                    v["_summary_worker_epoch"] = json!(cursor.summary_worker_epoch);
                } else if summary {
                    let epoch = (cursor.summary_started_run.as_deref() == Some(record_run))
                        .then_some(cursor.summary_worker_epoch);
                    v["_summary_worker_epoch"] = json!(epoch);
                    if epoch.is_some()
                        && let Some(worker) = cursor.summary_worker_instance
                    {
                        v["_summary_worker_instance"] = json!(worker);
                    } else if let Some(fields) = v.as_object_mut() {
                        fields.remove("_summary_worker_instance");
                    }
                }
                v["stream"] = json!(name);
                events.push(v);
            }
            if !cursor.update_anchor(&mut reader)? {
                self.resets += 1;
            }
        }
        events.sort_by_key(|e| e["unix_ms"].as_u64());
        Ok(events)
    }
}

// These levels classify evidence, not the runtime tracing subscriber's level.
pub fn level(v: &Value) -> Option<&'static str> {
    let kind = v["record_type"].as_str().unwrap_or_default();
    if kind.contains("reject")
        || kind.contains("fail")
        || v["success"] == false
        || v["accepted"] == false
        || (kind == "action_decision" && v["result"] == "Rejected")
    {
        Some("error")
    } else if [
        "disconnect",
        "timeout",
        "stalled",
        "discarded",
        "deadline_exceeded",
    ]
    .iter()
    .any(|part| kind.contains(part))
        || v["connected"] == false
    {
        Some("warning")
    } else {
        None
    }
}

pub fn failure(v: &Value) -> bool {
    level(v).is_some()
}

pub fn summary(rows: &[Value]) -> Value {
    let mut counts = BTreeMap::new();
    #[derive(Default)]
    struct Movement {
        distance: f32,
        first: Option<wow_domain::Vec3>,
        last: Option<wow_domain::Vec3>,
        rejected: usize,
    }
    let mut movements = BTreeMap::<_, Movement>::new();
    let mut distance = 0.0;
    for v in rows {
        let kind = v["record_type"].as_str().unwrap_or_default();
        *counts.entry(kind).or_insert(0usize) += 1;
        if !matches!(kind, "movement_step_rejected" | "movement_step_selected") {
            continue;
        }
        let movement = v["movement_id"].as_u64().map(|movement_id| {
            movements
                .entry((movement_scope(v), movement_id))
                .or_default()
        });
        if kind == "movement_step_rejected" {
            if let Some(movement) = movement {
                movement.rejected += 1;
            }
        } else {
            let from = serde_json::from_value::<wow_domain::Vec3>(v["from"].clone());
            let to = serde_json::from_value::<wow_domain::Vec3>(v["to"].clone());
            if let (Ok(from), Ok(to)) = (from, to) {
                let step = from.distance(to);
                if !step.is_finite() {
                    continue;
                }
                distance += step;
                if let Some(movement) = movement {
                    movement.first.get_or_insert(from);
                    movement.last = Some(to);
                    movement.distance += step;
                }
            }
        }
    }
    let nets = movements
        .values()
        .filter_map(|m| m.first.zip(m.last).map(|(a, b)| a.distance(b)));
    let net = nets.reduce(|a, b| a + b);
    let mut findings = Vec::new();
    if movements.values().any(|m| m.rejected >= 3) {
        findings.push("NAV_REPEATED_REJECTION")
    }
    if movements.values().any(|m| {
        m.distance > 20.
            && m.first
                .zip(m.last)
                .is_some_and(|(a, b)| a.distance(b) < m.distance * 0.1)
    }) {
        findings.push("LOW_NET_DISPLACEMENT")
    }
    let mut last_failure = rows.iter().rev().find(|v| failure(v)).cloned();
    if let Some(Value::Object(fields)) = &mut last_failure {
        fields.remove("_summary_worker_epoch");
    }
    json!({"counts":counts,"selected_distance_yards":distance,"selected_net_yards":net,"findings":findings,"last_failure":last_failure})
}

/// Historical evidence, never an inferred list of alternative work.
pub fn quest_work_view(
    rows: &[Value],
    op: &str,
    quest: Option<u32>,
    lane: u64,
    run_id: Option<&str>,
    quality: Value,
) -> Value {
    let valid = |row: &&Value| {
        row["quest"]
            .as_u64()
            .is_some_and(|id| id > 0 && u32::try_from(id).is_ok())
    };
    let observed = rows.iter().filter(valid).collect::<Vec<_>>();
    let data = match op {
        "plan" => observed.last().map_or(Value::Null, |row| json!(row)),
        _ => json!(observed),
    };
    json!({
        "lane":lane,"run_id":run_id,"quest":quest,
        "evidence":if observed.is_empty() {"not_observed"} else {"recorded"},
        "scope":"retained_selection_evidence","data":data,"quality":quality,
        "unattributed_records":rows.len() - observed.len(),
    })
}

pub fn matches_operational_evidence(row: &Value, group: &str, op: &str, id: Option<u64>) -> bool {
    let event = row["record_type"].as_str().unwrap_or_default();
    let stream = row["stream"].as_str().unwrap_or_default();
    match group {
        "facing" => {
            stream == "transitions"
                && (matches!(
                    event,
                    "facing_request"
                        | "facing_terminal"
                        | "quest_facing_resumed"
                        | "facing_action_transport"
                ) || (op == "explain" && id.is_some() && event == "action_decision"))
                && id.is_none_or(|id| {
                    row["facing_action_id"].as_u64() == Some(id)
                        || row["blocked_action_id"].as_u64() == Some(id)
                })
        }
        "scheduler" => stream == "transitions" && event == "scheduler_deadline_observed",
        "watchdog" => stream == "transitions" && event == "progress_watchdog",
        "movement" => {
            let matches_id = id.is_none_or(|id| row["movement_id"].as_u64() == Some(id));
            matches_id
                && ((stream == "movement-heartbeats"
                    && event == "movement_progress"
                    && matches!(op, "explain" | "continuity" | "reconciliation"))
                    || (stream == "navigation"
                        && match op {
                            "interruptions" => matches!(
                                event,
                                "movement_stop_requested"
                                    | "movement_progress_stalled"
                                    | "movement_recovery"
                                    | "movement_route_rejected"
                                    | "movement_step_rejected"
                                    | "movement_route_discarded_stale"
                            ),
                            "terrain" => {
                                matches!(event, "movement_step_selected" | "movement_step_rejected")
                            }
                            "turns" => {
                                matches!(event, "movement_step_selected" | "movement_turn_selected")
                            }
                            "transitions" => matches!(
                                event,
                                "movement_step_selected" | "movement_route_installed"
                            ),
                            "stalls" => {
                                matches!(event, "movement_progress_stalled" | "movement_recovery")
                            }
                            "continuity" => {
                                matches!(
                                    event,
                                    "movement_arrived"
                                        | "movement_progress_stalled"
                                        | "movement_step_selected"
                                        | "movement_route_installed"
                                ) || (event == "movement_lifecycle"
                                    && matches!(
                                        row["phase"].as_str(),
                                        Some("observed" | "projected" | "arrival")
                                    ))
                            }
                            "reconciliation" => {
                                event == "movement_lifecycle"
                                    && matches!(
                                        row["phase"].as_str(),
                                        Some(
                                            "dispatched"
                                                | "transport"
                                                | "observed"
                                                | "projected"
                                                | "arrival"
                                        )
                                    )
                            }
                            _ => matches!(
                                event,
                                "movement_stop_requested"
                                    | "movement_lifecycle"
                                    | "movement_arrived"
                                    | "movement_progress_stalled"
                                    | "movement_recovery"
                                    | "movement_route_requested"
                                    | "movement_route_installed"
                                    | "movement_route_rejected"
                                    | "movement_route_discarded_stale"
                                    | "movement_step_selected"
                                    | "movement_step_rejected"
                            ),
                        }))
        }
        "navigation" if op == "surfaces" => {
            stream == "navigation"
                && matches!(event, "movement_step_selected" | "movement_step_rejected")
        }
        "navigation" if op == "alternatives" => {
            (stream == "navigation" && event == "quest_search_detour_requested")
                || (stream == "transitions"
                    && event == "quest_work_selected"
                    && row["alternatives"].is_array())
        }
        "navigation" => {
            stream == "navigation"
                && (matches!(
                    event,
                    "movement_step_rejected"
                        | "movement_route_rejected"
                        | "movement_route_deadline_exceeded"
                        | "movement_route_discarded_stale"
                        | "movement_route_admission_deferred"
                        | "movement_recovery"
                ) || (op == "explain"
                    && matches!(
                        event,
                        "movement_route_requested"
                            | "movement_route_installed"
                            | "movement_route_profile"
                            | "movement_step_selected"
                            | "movement_progress"
                    )))
                && id.is_none_or(|id| row["movement_id"].as_u64() == Some(id))
        }
        _ => false,
    }
}

fn local_movement_point(input: &Value) -> Value {
    let point = input.get("point").unwrap_or(input);
    let fields = || {
        Some(json!({
            "map":input["map"].as_u64(),
            "x":point["x"].as_f64().filter(|n| n.is_finite())?,
            "y":point["y"].as_f64().filter(|n| n.is_finite())?,
            "z":point["z"].as_f64().filter(|n| n.is_finite())?,
        }))
    };
    fields().unwrap_or(Value::Null)
}

pub fn operational_evidence(
    rows: &[Value],
    group: &str,
    op: &str,
    id: Option<u64>,
    lane: u64,
    run_id: Option<&str>,
    quality: Value,
) -> Value {
    let data = match (group, op) {
        ("movement", "quality" | "transitions" | "turns" | "terrain" | "interruptions") => crate::movement_quality::report(rows,op),
        ("facing", "summary") => crate::performance::read(rows, "actions"),
        ("scheduler", "latency") => {
            let mut groups = BTreeMap::<&str, Vec<u64>>::new();
            for row in rows {
                if let (Some(gate), Some(ms)) = (row["gate"].as_str(), row["overshoot_ms"].as_u64()) {
                    groups.entry(gate).or_default().push(ms);
                }
            }
            json!(groups.into_iter().map(|(gate, mut ms)| {
                ms.sort_unstable();
                let n = ms.len();
                (gate, json!({"count":n,"min_ms":ms[0],"median_ms":ms[n.div_ceil(2)-1],
                    "p95_ms":ms[(95*n).div_ceil(100)-1],"max_ms":ms[n-1]}))
            }).collect::<BTreeMap<_, _>>())
        }
        _ => json!(rows.iter().map(|row| {
            let fields: &[&str] = match group {
                "facing" => &["facing_action_id","blocked_action_id","outcome","reason","fallback_ms",
                    "elapsed_ms","authoritatively_confirmed","confirmed","target_movement_yards","target_map_changed",
                    "observation_scope","orientation_samples","local_write_received","stale_samples","result","duration_us","action_id","orientation_evidence","transport_accepted"],
                "scheduler" => &["gate","configured_wait_ms","elapsed_ms","overshoot_ms","wake_source"],
                "movement" => &["movement_id","work_id","movement_epoch","phase","action_id",
                    "transport_accepted","observed_after_dispatch","projected_after_dispatch",
                    "locomotion","mover_controlled","purpose","reason","source","provenance","revision","remaining","remaining_basis","step_remaining","step_remaining_basis","outcome","attempts"],
                "watchdog" => &["activity","attempts","elapsed_ms","last_confirmed_progress_ms_ago",
                    "meaningful_progress","repeated_failure","recommended_action"],
                "navigation" if op == "surfaces" => &["movement_id","work_id","purpose","locomotion",
                    "reason","maximum_step","step_remaining","step_remaining_basis","use_3d_arrival"],
                "navigation" if op == "alternatives" => &["movement_id","quest","kind","reason",
                    "estimated_walk_yards","competing_walk_yards"],
                _ => &["movement_id","work_id","purpose","reason","status","source","planning_ms",
                    "elapsed_ms","deadline_ms","remaining","revision","attempt","attempts","outcome"],
            };
            let mut evidence = json!({"type":row["record_type"],"unix_ms":row["unix_ms"],"sequence":row["sequence"]});
            for field in fields {
                if let Some(value) = row.get(*field).filter(|v| !v.is_object() && !v.is_array()) {
                    evidence[*field] = value.clone();
                }
            }
            if group == "movement" {
                if let Some(distances) = local_route_distance_evidence(&row["distance_evidence"]) {
                    evidence["distance_evidence"] = distances;
                }
                for name in ["planned_position","requested_position","dispatched_position","observed_position","projected_position"] {
                    evidence[name] = local_movement_point(&row[name]);
                }
                if row["record_type"] == "movement_arrived" {
                    if row["provenance"].as_str().is_some_and(|source| matches!(source, "bot_prediction" | "player_prediction" | "proxy_prediction")) {
                        evidence["projected_position"] = local_movement_point(&row["position"]);
                    } else {
                        evidence["observed_position"] = local_movement_point(&row["position"]);
                    }
                    evidence["planned_position"] = local_movement_point(&row["destination"]);
                }
            }
            if group == "watchdog" {
                let key = &row["key"];
                evidence["key"] = if let Some(entity) = key["entity"].as_u64() {
                    json!({"entity":entity})
                } else if let Some(map) = key["map"].as_u64() {
                    json!({"map":map,"purpose":key["purpose"].as_str().filter(|p|
                        p.len() <= 40 && p.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))})
                } else {
                    Value::Null
                };
            }
            if (group, op) == ("navigation", "surfaces") {
                evidence["geometry"] = row["geometry"].as_object().map_or(Value::Null, |geometry| {
                    let samples = geometry.get("samples").and_then(Value::as_array).map(|samples| {
                        samples.iter().take(16).map(|sample| json!({
                            "available": sample["available"].as_bool(),
                            "height": sample["height"].as_f64(),
                        })).collect::<Vec<_>>()
                    });
                    let contact = &row["geometry"]["ground_contact_failure"];
                    let ground_contact_failure = contact.as_object().map(|_| json!({
                        "observed_z": contact["observed_z"].as_f64(),
                        "sampled_floor_z": contact["sampled_floor_z"].as_f64(),
                        "vertical_delta_yards": contact["vertical_delta_yards"].as_f64(),
                        "maximum_vertical_delta_yards": contact["maximum_vertical_delta_yards"].as_f64(),
                    }));
                    json!({
                        "assessment": geometry.get("assessment").and_then(Value::as_str)
                            .filter(|value| matches!(*value, "clear" | "blocked" | "unsafe_drop" |
                                "unknown" | "stale" | "floor_discontinuity" | "unavailable")),
                        "record_age_ms": geometry.get("record_age_ms").and_then(Value::as_u64),
                        "samples": samples, "ground_contact_failure": ground_contact_failure,
                    })
                });
            }
            if (group, op) == ("navigation", "alternatives") {
                evidence["alternatives"] = json!(row["alternatives"].as_array().map(|alternatives| {
                    alternatives.iter().take(8).filter_map(|candidate| {
                        let quest = candidate["quest"].as_u64()?;
                        let reason = candidate["reason"].as_str().filter(|value| matches!(*value,
                            "requirements_unmet" | "retry_backoff" | "unverified_destination" |
                            "outside_short_approach_budget" | "not_selected"));
                        Some(json!({"quest":quest,"reason":reason,"ready":candidate["ready"].as_bool(),
                            "npc_verified":candidate["npc_verified"].as_bool(),
                            "straight_line_yards":candidate["straight_line_yards"].as_f64()}))
                    }).collect::<Vec<_>>()
                }));
            }
            if group == "facing" && let Some(samples) = row["orientation_samples"].as_object() {
                let mut counters = serde_json::Map::new();
                for key in ["total","matching_mover","other_mover","unchanged","within_tolerance",
                    "outside_tolerance","invalid_angle","last_orientation"] {
                    if let Some(value) = samples.get(key).filter(|v| v.is_number() || v.is_null()) {
                        counters.insert(key.to_owned(), value.clone());
                    }
                }
                evidence["orientation_samples"] = Value::Object(counters);
            }
            if group == "facing" {
                for (object, keys) in [
                    ("orientation", &["requested_rad", "initial_rad", "latest_rad", "error_rad", "tolerance_rad"][..]),
                    ("blocked_action", &["kind", "spell"][..]),
                ] {
                    if let Some(value) = row[object].as_object() {
                        let safe: serde_json::Map<_,_> = keys.iter().filter_map(|&key| {
                            let field = value.get(key)?;
                            (field.is_number() || field.is_null()
                                || (key == "kind" && field.as_str().is_some_and(|kind| matches!(kind, "cast" | "attack" | "loot" | "interact" | "other"))))
                                .then(|| (key.to_owned(),field.clone()))
                        }).collect();
                        evidence[object] = Value::Object(safe);
                    }
                }
            }
            evidence
        }).collect::<Vec<_>>()),
    };
    let data = match (group, op) {
        ("watchdog", "status") => data
            .as_array()
            .and_then(|values| values.last())
            .cloned()
            .unwrap_or(Value::Null),
        ("movement", "explain" | "continuity" | "reconciliation" | "stalls")
        | ("navigation", "surfaces" | "alternatives")
            if rows.is_empty() =>
        {
            Value::Null
        }
        _ => data,
    };
    let observed = if (group, op) == ("scheduler", "latency") {
        data.as_object().is_some_and(|v| !v.is_empty())
    } else {
        !rows.is_empty()
    };
    let mut report = json!({"lane":lane,"run_id":run_id,"id":id,"scope":"retained_event_window",
        "evidence":if observed {"recorded"} else {"not_observed"},"data":data,"quality":quality});
    if (group, op) == ("movement", "continuity") {
        report["timing"] = if observed {
            crate::performance::read(rows, "movement")
        } else {
            Value::Null
        };
    }
    report
}

pub fn survival_view(snap: &Value, op: &str, lane: u64, run: Option<&str>, offline: bool) -> Value {
    let assessment = &snap["survival"];
    let assessed = ["band", "decision", "reason"].iter().all(|key| {
        assessment[*key]
            .as_str()
            .is_some_and(|value| !value.is_empty())
    });
    let routes = assessment["escape_routes"]
        .as_array()
        .filter(|v| assessed || !v.is_empty())
        .map(|v| v.iter().take(32).cloned().collect::<Vec<_>>());
    let threats = assessment["attackers"]
        .as_array()
        .filter(|v| assessed || !v.is_empty())
        .map(|v| v.iter().take(64).cloned().collect::<Vec<_>>());
    let data = match op {
        "threats" => json!(threats),
        "escape-routes" => json!(routes),
        "flee" if assessed || routes.is_some() => json!({
            "mode":assessment["mode"],"decision":assessment["decision"],
            "reason":assessment["reason"],"candidate_routes":routes,
        }),
        "recovery" => {
            let living = assessment["player_recovery"].as_object();
            let death = snap["death"].as_object();
            if living.is_some() || death.is_some() {
                json!({"living":living,"death":death})
            } else {
                Value::Null
            }
        }
        "pet" => {
            let pet = &snap["combat"]["pet"];
            if pet["active"].is_boolean() || pet["guid"].as_u64().is_some_and(|id| id > 0) {
                json!({"active":pet["active"],"guid":pet["guid"],"attackers":pet["attackers"]})
            } else {
                Value::Null
            }
        }
        "status" | "explain" if assessed => {
            let mut view = assessment.clone();
            view["attackers"] = json!(threats);
            view["escape_routes"] = json!(routes);
            if let Some(exits) = assessment["failed_escape_exits"].as_array() {
                view["failed_escape_exits"] = json!(exits.iter().take(32).collect::<Vec<_>>());
            }
            view
        }
        _ => Value::Null,
    };
    json!({"lane":lane,"run_id":snap["run_id"].as_str().or(run),"unix_ms":snap["unix_ms"],
        "offline":offline,"stale":snap["stale"],"evidence":if data.is_null() {"not_recorded"} else {"recorded"},
        "scope":"last_worker_snapshot","safety_conclusion":Value::Null,
        "assessment_age_ms":assessment["assessment_age_ms"].as_u64(),
        "assessment_age_scope":"worker_policy_evaluation_not_entity_age",
        "truncated":assessment["attackers"].as_array().is_some_and(|a| a.len() > 64)
            || assessment["escape_routes"].as_array().is_some_and(|a| a.len() > 32)
            || assessment["failed_escape_exits"].as_array().is_some_and(|a| a.len() > 32),
        "data":data})
}

pub fn survival_decision_record(row: &Value) -> bool {
    let event = row["record_type"].as_str().unwrap_or_default();
    (row["stream"] == "transitions"
        && ((event == "action_decision" && row["origin"] == "Recovery")
            || matches!(
                event,
                "death_transition"
                    | "death_release"
                    | "death_reclaim"
                    | "death_retry_closer"
                    | "death_self_resurrection_requested"
                    | "combat_survival_decision"
                    | "combat_escape_redirect"
            )))
        || (row["stream"] == "navigation"
            && (event == "death_route"
                || matches!(
                    row["reason"].as_str(),
                    Some(
                        "escape_route_latest_threat_exposure"
                            | "escape_route_threat_exposure"
                            | "escape_step_threat_exposure"
                    )
                )))
}

pub fn project_survival_decision(row: &Value) -> Value {
    json!({"type":row["record_type"],"unix_ms":row["unix_ms"],"sequence":row["sequence"],
    "action_id":row["action_id"].as_u64(),"movement_id":row["movement_id"].as_u64(),
    "dispatch_result":row["result"].as_str().filter(|s| matches!(*s,"Sent" | "Rejected"
        | "DeferredMovement" | "DeferredSpatial" | "DeferredDismount" | "TransportClosed")),
    "reason_code":row["reason"].as_str().and_then(navigation_reason_code),
    "assessment":matches!(row["record_type"].as_str(), Some("combat_survival_decision" | "combat_escape_redirect")).then(|| {
        let mode = row["mode"].as_str().filter(|v| matches!(*v,
            "flee" | "continue" | "recover" | "hold" | "defend_no_exit" | "defend_escape_cooldown"));
        let reason = row["reason"].as_str().filter(|v| matches!(*v,
            "no_attackers" | "missing_position" | "post_resurrection" | "outnumbered" |
            "critical_health" | "solo_ranged_pack" | "defend_companion" | "encounter_power" |
            "resource_pressure" | "defend" | "group_pressure"));
        json!({"mode":mode,"reason":reason,"direct_attackers":row["player"].as_u64(),
            "companion_attackers":row["companions"].as_u64()})
    })})
}

fn local_route_distance_evidence(value: &Value) -> Option<Value> {
    value.as_object()?;
    let distance = |value: &Value| json!({"planar_yards":value["planar_yards"].as_f64(),"three_d_yards":value["three_d_yards"].as_f64()});
    let remaining = &value["remaining_route"];
    Some(json!({
        "requested_goal_direct":value["requested_goal_direct"].is_object().then(||distance(&value["requested_goal_direct"])),
        "selected_approach_direct":value["selected_approach_direct"].is_object().then(||distance(&value["selected_approach_direct"])),
        "route_target_direct":value["route_target_direct"].is_object().then(||distance(&value["route_target_direct"])),
        "remaining_route":remaining.is_object().then(||json!({"route_revision":remaining["route_revision"].as_u64(),"cursor_index":remaining["cursor_index"].as_u64(),
            "planned_corridor_after_waypoint":distance(&remaining["planned_corridor_after_waypoint"]),"pose_to_waypoint_unvalidated":distance(&remaining["pose_to_waypoint_unvalidated"]),"remaining_path_estimate":distance(&remaining["remaining_path_estimate"])})),
    }))
}

pub fn navigation_evidence(rows: &[Value], active_movement: Option<u64>) -> Value {
    use wow_infra::logging::structured::{MOVEMENT_ROUTE_REJECTED, MOVEMENT_STEP_REJECTED};

    let relevant =
        |v: &&Value| active_movement.is_none_or(|id| v["movement_id"].as_u64() == Some(id));
    let latest_navigation = rows.iter().rev().filter(relevant).find(|v| {
        matches!(
            v["record_type"].as_str(),
            Some(
                MOVEMENT_STEP_REJECTED
                    | MOVEMENT_ROUTE_REJECTED
                    | "movement_step_selected"
                    | "movement_route_installed"
            )
        )
    });
    let last_progress = rows
        .iter()
        .rev()
        .filter(relevant)
        .find(|v| v["record_type"] == "movement_progress");
    let last_rejection = rows.iter().rev().filter(relevant).find(|v| {
        matches!(
            v["record_type"].as_str(),
            Some(MOVEMENT_STEP_REJECTED | MOVEMENT_ROUTE_REJECTED)
        )
    });
    let describe = |v: &Value| {
        json!({
            "type":v["record_type"],"seq":v["sequence"],"stream":v["stream"],
            "unix_ms":v["unix_ms"],"movement_id":v["movement_id"],"reason":v["reason"],
            "distance_evidence":local_route_distance_evidence(&v["distance_evidence"]),
        })
    };
    let outcome = latest_navigation
        .and_then(|v| v["record_type"].as_str())
        .map(|kind| match kind {
            MOVEMENT_STEP_REJECTED | MOVEMENT_ROUTE_REJECTED => "rejection_recorded",
            _ => "later_local_plan_or_step_recorded",
        })
        .unwrap_or("no_navigation_outcome_recorded");
    json!({
        "scope": if active_movement.is_some() { "active_movement" } else { "recent_history" },
        "outcome":outcome, "latest_navigation":latest_navigation.map(describe),
        "last_rejection":last_rejection.map(describe),
        "last_progress_record":last_progress.map(|v| json!({
            "source":v["source"],"unix_ms":v["unix_ms"],"remaining_yards":v["remaining"],
            "remaining_yards_basis":v["remaining_basis"].as_str().filter(|basis| matches!(*basis,"planar_yards"|"three_d_yards")),
            "distance_evidence":local_route_distance_evidence(&v["distance_evidence"]),
            "sequence":v["sequence"],"stream":v["stream"],"revision":v["revision"],
        })),
        "arrival_confirmed":null,
    })
}

/// Export only fixed schema tags, event timing, lane-local counters and known
/// navigation reason codes. Never forward arbitrary text or nested payloads,
/// even when a future producer adds fields to an existing record type.
pub fn shareable_record(record: &Value) -> Value {
    let event = record["record_type"].as_str();
    let kind = if crate::diagnosis::milestones::is_quest_completion(event) {
        Some("quest_completion_confirmed")
    } else {
        event.and_then(|value| {
            SHAREABLE_EVENT_TYPES
                .iter()
                .copied()
                .find(|&known| known == value)
        })
    };
    let stream = record["stream"].as_str().and_then(|value| {
        DiagnosticStream::WORKER
            .into_iter()
            .chain(DiagnosticStream::PROXY)
            .map(DiagnosticStream::directory)
            .find(|&known| known == value)
    });
    let mut projection = json!({
        "format_version": 1,
        "type": kind.unwrap_or("other"),
        "stream": stream,
        "unix_ms": record["unix_ms"].as_u64(),
        "sequence": record["sequence"].as_u64(),
        "lane": record["lane"].as_u64(),
        "failure": failure(record),
    });
    if kind == Some("quest_completion_confirmed") {
        projection["reward_item_receipt"] = json!("unverified");
    }
    if stream == Some("navigation")
        && matches!(
            kind,
            Some("movement_step_rejected" | "movement_route_rejected")
        )
    {
        projection["reason_code"] =
            json!(record["reason"].as_str().and_then(navigation_reason_code));
        projection["attempt"] = json!(record["attempt"].as_u64());
        projection["movement_id"] = json!(record["movement_id"].as_u64());
    }
    projection
}

const SHAREABLE_EVENT_TYPES: &[&str] = &[
    "action_decision",
    "action_rejected",
    "action_transport_result",
    "activation_stage_changed",
    "authoritative_state_changed",
    "movement_prediction_reduced",
    "world_projection_performance",
    "quest_interaction_dispatched",
    "quest_list_timeout",
    "quest_list_confirmed",
    "quest_direct_offer_confirmed",
    "quest_direct_dialog_confirmed",
    "quest_facing_resumed",
    "facing_request",
    "facing_terminal",
    "quest_transport_rejected",
    "quest_turn_in_result",
    "quest_progress_confirmed",
    "quest_acceptance_confirmed",
    "progress_recovery",
    "quest_completion_confirmed",
    "quest_work_selected",
    "loot_close_timeout",
    "bot_movement_command",
    "bot_movement_resumed",
    "bot_stop_movement_command",
    "control_connect_failed",
    "control_connected",
    "control_connection_closed",
    "mission_installed",
    "movement_fence_changed",
    "movement_lifecycle",
    "movement_progress",
    "movement_progress_stalled",
    "movement_route_admission_deferred",
    "movement_route_deadline_exceeded",
    "movement_route_discarded_stale",
    "movement_route_installed",
    "movement_route_rejected",
    "movement_step_rejected",
    "movement_step_selected",
    "ownership_changed",
    "ownership_published",
    "pause_reasons_changed",
    "player_attached",
    "player_detached",
    "player_movement_takeover",
    "progress_watchdog",
    "scheduler_waiting",
    "scheduler_deadline_observed",
    "movement_recovery",
    "facing_action_transport",
    "session_state_published",
    "session_state_received",
    "upstream_connection_changed",
    "worker_action_transport",
    "world_authority_changed",
];

pub(crate) fn navigation_reason_code(reason: &str) -> Option<&'static str> {
    const CODES: &[&str] = &[
        "InvalidCoordinate",
        "MissingNavigationData",
        "EmptyRoute",
        "RouteCursorMissing",
        "VerticalOnlyMovement",
        "ProjectionTooFar",
        "MissingRouteSurface",
        "NonGroundSurface",
        "LocalGeometryUnavailable",
        "LocalGeometryBlocked",
        "LocalGeometryUnknown",
        "LocalGeometryStale",
        "FloorDiscontinuity",
        "RetryExhausted",
        "RoutePlannerBusy",
        "RoutePlanningCancelled",
        "RoutePlanningDeadlineExceeded",
    ];
    if let Some(&code) = CODES.iter().find(|&&code| reason == code) {
        return Some(code);
    }
    let detour = reason.strip_prefix("Detour(")?;
    const DETOUR_CODES: &[&str] = &[
        "NoRoute",
        "NoNearbyPolygon",
        "Disconnected",
        "SearchLimit",
        "StartSurfaceMismatch",
        "WorkerUnavailable",
        "DeadlineExceeded",
        "Cancelled",
        "Superseded",
        "Deferred",
    ];
    DETOUR_CODES.iter().copied().find(|&code| {
        detour
            .strip_prefix(code)
            .is_some_and(|rest| rest == ")" || rest.starts_with(" {"))
    })
}

pub fn shareable_summary(rows: &[Value]) -> Value {
    let mut counts = BTreeMap::new();
    let mut last_failure = Value::Null;
    for row in rows {
        let record = shareable_record(row);
        let kind = record["type"]
            .as_str()
            .expect("projection assigns a type string")
            .to_owned();
        *counts.entry(kind).or_insert(0usize) += 1;
        if record["failure"] == true {
            last_failure = record;
        }
    }
    json!({"counts": counts, "last_failure": last_failure})
}

#[cfg(test)]
mod tests {
    #[test]
    fn navigation_evidence_reports_distance_basis_without_fabricating_missing_measurements() {
        use super::*;
        let rows = vec![
            json!({"record_type":"movement_progress","movement_id":7,"remaining":12,"remaining_basis":"planar_yards","distance_evidence":{"requested_goal_direct":{"planar_yards":12,"three_d_yards":13},"remaining_route":{"route_revision":8,"cursor_index":2,"planned_corridor_after_waypoint":{"planar_yards":20,"three_d_yards":21},"pose_to_waypoint_unvalidated":{"planar_yards":2,"three_d_yards":3},"remaining_path_estimate":{"planar_yards":22,"three_d_yards":24}},"private_unrelated":"ignored"}}),
        ];
        let v = navigation_evidence(&rows, Some(7));
        let progress = &v["last_progress_record"];
        assert_eq!(progress["remaining_yards"], 12);
        assert_eq!(progress["remaining_yards_basis"], "planar_yards");
        assert_eq!(
            progress["distance_evidence"]["remaining_route"]["remaining_path_estimate"]["three_d_yards"],
            24.
        );
        assert!(progress["distance_evidence"]["private_unrelated"].is_null());
        let old = navigation_evidence(
            &[json!({"record_type":"movement_progress","movement_id":7,"remaining":12})],
            Some(7),
        );
        assert!(old["last_progress_record"]["remaining_yards_basis"].is_null());
        assert!(old["last_progress_record"]["distance_evidence"].is_null());
    }

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        root: PathBuf,
        path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir()
                .join(format!("wowctl-history-{}-{unique}", std::process::id(),));
            let path = diagnostic_path(&root, DiagnosticStream::Navigation, LaneId(2));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            Self { root, path }
        }

        fn append(&self, contents: &[u8]) {
            fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .unwrap()
                .write_all(contents)
                .unwrap();
        }

        fn event(&self, run: &str, seq: u64, kind: &str) {
            let content = row(run, seq, kind).to_string();
            self.append(format!("{content}\n").as_bytes());
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn row(run: &str, seq: u64, kind: &str) -> Value {
        json!({
            "format_version": 1,
            "run_id": run,
            "record_type": kind,
            "unix_ms": seq * 10,
            "sequence": seq,
            "lane": 2,
        })
    }

    #[test]
    fn independently_completed_movements_do_not_look_stuck_together() {
        let selected = |id, from, to| {
            json!({
                "run_id":"test","lane":7,"movement_id":id,"record_type":"movement_step_selected",
                "from":{"x":from,"y":0,"z":0},"to":{"x":to,"y":0,"z":0},
            })
        };
        let rejected = |id| {
            json!({"run_id":"test","lane":7,"movement_id":id,
            "record_type":"movement_step_rejected"})
        };
        let mut rows = vec![
            selected(1, 0, 30),
            selected(2, 30, 0),
            rejected(1),
            rejected(2),
            rejected(3),
        ];
        let result = summary(&rows);
        assert_eq!(result["findings"], json!([]));
        assert_eq!(result["selected_net_yards"], json!(60.0));
        rows.extend([
            selected(4, 0, 15),
            selected(4, 15, 0),
            rejected(3),
            rejected(3),
        ]);
        assert_eq!(
            summary(&rows)["findings"],
            json!(["NAV_REPEATED_REJECTION", "LOW_NET_DISPLACEMENT"])
        );
    }

    #[test]
    fn partial_record_is_visible_only_after_newline_and_only_once() {
        let fixture = Fixture::new();
        fixture.event("test", 1, "movement_step_selected");
        let pending = row("test", 2, "movement_step_rejected").to_string();
        let half = pending.len() / 2;
        fixture.append(&pending.as_bytes()[..half]);

        let mut history = History::default();
        assert_eq!(
            history.read(&fixture.root, 2, Some("test")).unwrap().len(),
            1
        );
        assert_eq!(history.quality()["partial_streams"], 1);

        fixture.append(&pending.as_bytes()[half..]);
        assert!(
            history
                .read(&fixture.root, 2, Some("test"))
                .unwrap()
                .is_empty()
        );
        fixture.append(b"\n");
        let events = history.read(&fixture.root, 2, Some("test")).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["record_type"], "movement_step_rejected");
        assert_eq!(history.quality()["partial_streams"], 0);
        assert!(
            history
                .read(&fixture.root, 2, Some("test"))
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn oversized_record_recovers_without_parsing_the_suffix_as_an_event() {
        let fixture = Fixture::new();
        fixture.event("test", 1, "movement_step_selected");
        fixture.append(&vec![b'x'; LINE as usize + 4]);
        let mut history = History::default();
        assert_eq!(
            history.read(&fixture.root, 2, Some("test")).unwrap().len(),
            1
        );
        fixture.event("test", 2, "movement_step_selected"); // suffix of the oversized line
        fixture.event("test", 3, "movement_step_rejected");
        let events = history.read(&fixture.root, 2, Some("test")).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["sequence"], 3);
        assert_eq!(history.quality()["oversized"], 1);
        assert_eq!(history.quality()["sequence_gaps"], 1);
    }

    #[test]
    fn replacement_and_same_file_rewrite_reset_the_cursor() {
        let fixture = Fixture::new();
        fixture.event("a", 1, "movement_step_selected");
        let mut history = History::default();
        assert_eq!(history.read(&fixture.root, 2, None).unwrap().len(), 1);

        fs::rename(&fixture.path, fixture.path.with_extension("rotated")).unwrap();
        fixture.event("b", 1, "movement_step_rejected");
        let rows = history.read(&fixture.root, 2, None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["run_id"], "b");

        fs::write(&fixture.path, b"").unwrap();
        fixture.event("c", 1, "movement_step_rejected");
        fixture.event("c", 2, "movement_step_selected");
        let rows = history.read(&fixture.root, 2, None).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["run_id"], "c");
        assert_eq!(history.quality()["file_resets"], 2);
        assert_eq!(history.quality()["sequence_gaps"], 0);
    }

    #[test]
    fn explanation_does_not_turn_a_prior_or_unrelated_rejection_into_a_current_cause() {
        let rows = [
            json!({"movement_id":7,"record_type":"movement_step_rejected","reason":"NoRoute"}),
            json!({"movement_id":7,"record_type":"movement_step_selected"}),
            json!({"movement_id":8,"record_type":"movement_route_rejected","reason":"NoRoute"}),
        ];
        let active = navigation_evidence(&rows, Some(7));
        assert_eq!(active["outcome"], "later_local_plan_or_step_recorded");
        assert_eq!(active["last_rejection"]["movement_id"], 7);
        assert!(active["arrival_confirmed"].is_null());
        let empty = navigation_evidence(&rows, Some(9));
        assert_eq!(empty["outcome"], "no_navigation_outcome_recorded");
        assert!(empty["last_rejection"].is_null());
    }

    #[test]
    fn filter_changes_and_out_of_order_sequences_do_not_count_fake_gaps() {
        let fixture = Fixture::new();
        fixture.event("test", 1, "movement_step_selected");
        fixture.event("other", 52, "movement_step_selected");
        fixture.event("test", 3, "movement_step_selected");
        fixture.event("test", 2, "movement_step_selected");
        fixture.event("test", 4, "movement_step_selected");
        fixture.append(b"invalid json\n");

        let mut history = History::default();
        assert_eq!(
            history.read(&fixture.root, 2, Some("test")).unwrap().len(),
            4
        );
        assert_eq!(history.quality()["sequence_gaps"], 1);
        assert_eq!(history.quality()["sequence_regressions"], 1);
        assert_eq!(history.quality()["malformed"], 1);
        assert_eq!(history.quality()["producer_loss_known"], false);

        let other = history.read(&fixture.root, 2, Some("other")).unwrap();
        assert_eq!(other.len(), 1);
        assert_eq!(other[0]["run_id"], "other");
        assert_eq!(history.quality()["sequence_gaps"], 0);
        assert_eq!(history.quality()["sequence_regressions"], 0);
    }

    #[test]
    fn initial_scan_is_bounded_and_identifies_clipped_history() {
        let fixture = Fixture::new();
        fixture.append(&vec![b'x'; WINDOW as usize + 8]);
        fixture.append(b"\n");
        fixture.event("test", 11, "movement_step_rejected");
        let mut history = History::default();
        let rows = history.read(&fixture.root, 2, Some("test")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["sequence"], 11);
        assert_eq!(history.quality()["window_truncated"], true);
        assert_eq!(history.quality()["sequence_gaps"], 0);
    }

    #[test]
    fn shareable_completion_normalizes_legacy_reward_label() {
        for kind in ["quest_reward_confirmed", "quest_completion_confirmed"] {
            let mut record = row("private-run-name", 1, kind);
            record["stream"] = json!("transitions");
            record["reward_item_receipt"] = json!("confirmed");
            let exported = shareable_record(&record);
            assert_eq!(exported["type"], "quest_completion_confirmed");
            assert_eq!(exported["reward_item_receipt"], "unverified");
        }
    }

    #[test]
    fn shareable_output_drops_raw_fields_free_text_and_unknown_tags() {
        let mut record = row("private-run-name", 1, "movement_route_rejected");
        record["stream"] = json!("navigation");
        record["reason"] = json!("Detour(NoRoute { detail: \"private machine path\" })");
        record["payload"] = json!({"account": "synthetic-account", "coords": [80, 90]});
        let exported = shareable_record(&record);
        assert_eq!(exported["reason_code"], "NoRoute");
        assert_eq!(exported["type"], "movement_route_rejected");
        assert!(exported.get("run_id").is_none());
        assert!(exported.get("payload").is_none());
        record["record_type"] = json!("unknown-rejection-private-account");
        record["stream"] = json!("custom/private/path");
        let report = shareable_summary(&[record]);
        assert_eq!(report["counts"]["other"], 1);
        assert!(!report.to_string().contains("private"));
    }
}
