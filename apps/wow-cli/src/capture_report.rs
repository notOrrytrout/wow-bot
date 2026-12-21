//! Offline, allowlisted summaries of local capture metadata. No source paths or
//! raw records are included in successful reports or read errors.
use anyhow::{Result, bail, ensure};
use clap::{Arg, ArgAction, ArgMatches, Command, value_parser};
use serde::Serialize;
use serde_json::Value;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BinaryHeap, HashMap},
    fs::File,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
};

const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_RECORDS: usize = 500_000;
const MAX_DIAGNOSTIC_RUNS: usize = 4096;
const MAX_RUN_ID_LENGTH: usize = 256;
const MAX_DIAGNOSTIC_FILES: usize = 12;

pub fn command() -> Command {
    Command::new("report")
        .about("Summarize local capture metadata without exporting private records")
        .arg(
            Arg::new("action")
                .long("action")
                .required(true)
                .value_parser(value_parser!(PathBuf)),
        )
        .arg(
            Arg::new("diagnostic")
                .long("diagnostic")
                .action(ArgAction::Append)
                .value_parser(value_parser!(PathBuf)),
        )
        .arg(
            Arg::new("timeline")
                .long("timeline")
                .default_value("30")
                .value_parser(value_parser!(u16).range(0..=200)),
        )
}

pub fn run(matches: &ArgMatches) -> Result<u8> {
    // This deliberately does not use AppPaths or operator IPC.
    let inputs: Vec<_> = matches
        .get_many::<PathBuf>("diagnostic")
        .into_iter()
        .flatten()
        .collect();
    if inputs.len() > MAX_DIAGNOSTIC_FILES {
        eprintln!("wowctl debug report: use at most 12 diagnostics streams");
        return Ok(2);
    }
    let action_path = matches
        .get_one::<PathBuf>("action")
        .expect("required action");
    let timeline_limit = usize::from(
        *matches
            .get_one::<u16>("timeline")
            .expect("default timeline"),
    );
    let (action, window) = action_summary(action_path, timeline_limit)?;
    let diagnostics: Vec<_> = inputs
        .into_iter()
        .map(|path| diagnostic_summary(path, window))
        .collect::<Result<_>>()?;
    let complete =
        action.status == "closed" && diagnostics.iter().all(|summary| summary.malformed == 0);
    let report = Report {
        format_version: 1,
        action,
        diagnostics,
    };
    let mut bytes = if matches.get_flag("json") || matches.get_flag("jsonl") {
        serde_json::to_vec(&report)
    } else {
        serde_json::to_vec_pretty(&report)
    }
    .map_err(|_| anyhow::anyhow!("report serialization failed"))?;
    bytes.push(b'\n');
    if let Some(path) = super::val(matches, "output") {
        super::save(Path::new(path), &bytes)
            .map_err(|_| anyhow::anyhow!("cannot create report output"))?;
    } else {
        io::stdout()
            .lock()
            .write_all(&bytes)
            .map_err(|_| anyhow::anyhow!("report write failed"))?;
    }
    Ok(if complete { 0 } else { 2 })
}

#[derive(Serialize)]
struct Report {
    format_version: u8,
    action: ActionSummary,
    diagnostics: Vec<DiagnosticSummary>,
}

fn read_error(error: io::Error) -> anyhow::Error {
    // Report only a known kind, never an OS-provided path or log bytes.
    anyhow::anyhow!(match error.kind() {
        io::ErrorKind::NotFound => "input file not found",
        io::ErrorKind::PermissionDenied => "input permission denied",
        _ => "input read failed",
    })
}

fn for_each_record(path: &Path, mut visitor: impl FnMut(Value) -> Result<()>) -> Result<()> {
    let mut data = BufReader::new(File::open(path).map_err(read_error)?);
    let mut line = Vec::new();
    for _ in 0..MAX_RECORDS {
        line.clear();
        let bytes = data
            .by_ref()
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut line)
            .map_err(read_error)?;
        if bytes == 0 {
            return Ok(());
        }
        if bytes > MAX_LINE_BYTES {
            bail!("a record exceeds the 64 KiB limit");
        }
        if !line.ends_with(b"\n") {
            visitor(Value::Null)?;
            return Ok(());
        }
        visitor(serde_json::from_slice(&line).unwrap_or(Value::Null))?;
    }
    ensure!(
        data.fill_buf().map_err(read_error)?.is_empty(),
        "capture exceeds the record limit; select a shorter capture"
    );
    Ok(())
}

#[derive(Default, Serialize)]
struct ActionSummary {
    status: &'static str,
    malformed: usize,
    packets: usize,
    marks: usize,
    positions: usize,
    redacted: usize,
    truncated: usize,
    top_packets: Vec<PacketCount>,
    timeline: Vec<PacketSample>,
    timeline_omitted: usize,
    packet_window_ms: Option<u64>,
}
#[derive(Serialize)]
struct PacketCount {
    stream: &'static str,
    direction: &'static str,
    opcode: u32,
    count: usize,
}
#[derive(Serialize)]
struct PacketSample {
    offset_ms: u64,
    stream: &'static str,
    direction: &'static str,
    opcode: u32,
    bytes: u32,
}

type Window = Option<(u64, u64)>;
type PacketKey = (&'static str, &'static str, u32);

fn packet(row: &Value) -> Option<(u64, PacketKey, u32)> {
    let stamp = row["unix_ms"].as_u64()?;
    let opcode = u32::try_from(row["opcode"].as_u64()?).ok()?;
    let bytes = u32::try_from(row["body_len"].as_u64()?).ok()?;
    let stream = match row["stream"].as_str()? {
        "bot" => "bot",
        "bot_mirror" => "bot_mirror",
        "player" => "player",
        "world" => "world",
        "proxy" => "proxy",
        "headless" => "headless",
        _ => "other",
    };
    let direction = match row["direction"].as_str()? {
        "C2S" => "C2S",
        "S2C" => "S2C",
        _ => return None,
    };
    Some((stamp, (stream, direction, opcode), bytes))
}

fn action_summary(path: &Path, timeline_limit: usize) -> Result<(ActionSummary, Window)> {
    let mut out = ActionSummary {
        status: "incomplete",
        ..Default::default()
    };
    let mut window: Window = None;
    let (mut started, mut stopped) = (false, false);
    let mut counts = BTreeMap::<PacketKey, usize>::new();
    let mut timeline = BinaryHeap::new();
    for_each_record(path, |row| {
        match row["event"].as_str() {
            Some("start") if !started => started = true,
            Some("stop") if started && !stopped => stopped = true,
            _ if !started || stopped => out.malformed += 1,
            Some("mark") => out.marks += 1,
            Some("position") => out.positions += 1,
            Some("packet") => {
                let Some((stamp, key, bytes)) = packet(&row) else {
                    out.malformed += 1;
                    return Ok(());
                };
                out.packets += 1;
                out.redacted += usize::from(!row["redaction_reason"].is_null());
                out.truncated += usize::from(row["body_truncated"].as_bool() == Some(true));
                window = Some(window.map_or((stamp, stamp), |(first, last)| {
                    (first.min(stamp), last.max(stamp))
                }));
                *counts.entry(key).or_default() += 1;
                let entry = (stamp, out.packets, key, bytes);
                if timeline.len() < timeline_limit {
                    timeline.push(entry);
                } else if let Some(mut latest) = timeline.peek_mut()
                    && entry < *latest
                {
                    *latest = entry;
                }
            }
            _ => out.malformed += 1,
        }
        Ok(())
    })?;
    if started && stopped && out.malformed == 0 {
        out.status = "closed";
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_unstable_by_key(|&(key, count)| (Reverse(count), key));
    out.top_packets = counts
        .into_iter()
        .take(25)
        .map(|((stream, direction, opcode), count)| PacketCount {
            stream,
            direction,
            opcode,
            count,
        })
        .collect();
    if let Some((first, last)) = window {
        out.packet_window_ms = Some(last - first);
        out.timeline = timeline
            .into_sorted_vec()
            .into_iter()
            .map(
                |(stamp, _, (stream, direction, opcode), bytes)| PacketSample {
                    offset_ms: stamp - first,
                    stream,
                    direction,
                    opcode,
                    bytes,
                },
            )
            .collect();
    }
    out.timeline_omitted = out.packets - out.timeline.len();
    Ok((out, window))
}

#[derive(Default, Serialize)]
struct DiagnosticSummary {
    records: usize,
    within_packet_window: usize,
    malformed: usize,
    sequence_gaps: u128,
    sequence_restarts: usize,
    run_starts: usize,
}
fn diagnostic_summary(path: &Path, window: Window) -> Result<DiagnosticSummary> {
    let mut out = DiagnosticSummary::default();
    let mut latest = HashMap::<String, u64>::new();
    for_each_record(path, |row| {
        let (Some(stamp), Some(sequence @ 1..), Some(run)) = (
            row["unix_ms"].as_u64(),
            row["sequence"].as_u64(),
            row["run_id"].as_str(),
        ) else {
            out.malformed += 1;
            return Ok(());
        };
        if row["format_version"].as_u64() != Some(1)
            || run.is_empty()
            || run.chars().count() > MAX_RUN_ID_LENGTH
        {
            out.malformed += 1;
            return Ok(());
        }
        out.records += 1;
        out.within_packet_window +=
            usize::from(window.is_some_and(|(first, last)| (first..=last).contains(&stamp)));
        out.run_starts += usize::from(row["record_type"].as_str() == Some("run_started"));
        if let Some(previous) = latest.get_mut(run) {
            if sequence > *previous {
                out.sequence_gaps += u128::from(sequence - *previous - 1);
                *previous = sequence;
            } else {
                out.sequence_restarts += 1;
            }
        } else {
            ensure!(
                latest.len() < MAX_DIAGNOSTIC_RUNS,
                "diagnostics exceed the run limit; select a shorter capture"
            );
            latest.insert(run.to_owned(), sequence);
        }
        Ok(())
    })?;
    Ok(out)
}
