//! Bounded asynchronous JSONL diagnostics shared by workers and the proxy.

use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, SyncSender},
    },
};
use wow_domain::{LaneId, time::Millis};

pub const MOVEMENT_STEP_REJECTED: &str = "movement_step_rejected";
pub const MOVEMENT_ROUTE_REJECTED: &str = "movement_route_rejected";

const QUEUE_CAPACITY: usize = 4096;
const DIAGNOSTIC_FORMAT_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum DiagnosticStream {
    Navigation,
    MovementHeartbeat,
    Transition,
    Network,
    ProxySession,
    ProxyMovement,
}

impl DiagnosticStream {
    pub const WORKER: [Self; 4] = [
        Self::Navigation,
        Self::MovementHeartbeat,
        Self::Transition,
        Self::Network,
    ];

    pub const PROXY: [Self; 2] = [Self::ProxySession, Self::ProxyMovement];

    pub const fn directory(self) -> &'static str {
        match self {
            Self::Navigation => "navigation",
            Self::MovementHeartbeat => "movement-heartbeats",
            Self::Transition => "transitions",
            Self::Network => "network",
            Self::ProxySession => "proxy/sessions",
            Self::ProxyMovement => "proxy/movement",
        }
    }

    pub const fn worker_env_key(self) -> Option<&'static str> {
        match self {
            Self::Navigation => Some("WOW_BOT_NAVIGATION_LOG"),
            Self::MovementHeartbeat => Some("WOW_BOT_MOVEMENT_HEARTBEAT_LOG"),
            Self::Transition => Some("WOW_BOT_TRANSITION_LOG"),
            Self::Network => Some("WOW_BOT_NETWORK_LOG"),
            Self::ProxySession | Self::ProxyMovement => None,
        }
    }

    fn flush_policy(self) -> FlushPolicy {
        match self {
            Self::Navigation | Self::MovementHeartbeat => FlushPolicy::FirstThenEvery(5),
            _ => FlushPolicy::EveryRecord,
        }
    }
}

pub fn diagnostic_path(log_dir: &Path, stream: DiagnosticStream, lane: LaneId) -> PathBuf {
    log_dir
        .join(stream.directory())
        .join(format!("{lane}.jsonl"))
}

/// The latest published observation uses the same per-lane naming as transitions.
pub fn diagnostic_snapshot_path(log_dir: &Path, lane: LaneId) -> PathBuf {
    diagnostic_path(log_dir, DiagnosticStream::Transition, lane).with_extension("snapshot.json")
}

#[derive(Clone)]
pub struct DiagnosticLogger {
    sender: Option<SyncSender<Command>>,
    dropped: Arc<AtomicU64>,
    run_id: Arc<str>,
}

impl std::fmt::Debug for DiagnosticLogger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiagnosticLogger")
            .field("run_id", &self.run_id)
            .field("enabled", &self.sender.is_some())
            .finish()
    }
}

enum Command {
    Record {
        stream: DiagnosticStream,
        lane: LaneId,
        record_type: String,
        fields: Value,
    },
    Snapshot(LaneId, Value),
    Flush(mpsc::Sender<()>),
}

impl DiagnosticLogger {
    /// Start one writer thread for all supplied streams. File setup failures
    /// disable only the affected stream and never stop runtime work.
    pub fn new(
        run_id: impl Into<Arc<str>>,
        files: impl IntoIterator<Item = (DiagnosticStream, LaneId, PathBuf)>,
    ) -> Self {
        let run_id = run_id.into();
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let dropped = Arc::new(AtomicU64::new(0));
        let files: Vec<_> = files.into_iter().collect();
        let writer_dropped = Arc::clone(&dropped);
        let sender = match std::thread::Builder::new()
            .name("wow-bot-diagnostics".into())
            .spawn(move || writer_loop(receiver, files, &writer_dropped))
        {
            Ok(_) => Some(sender),
            Err(error) => {
                tracing::warn!(%error, "structured diagnostics disabled: writer thread could not start");
                None
            }
        };
        Self {
            sender,
            dropped,
            run_id,
        }
    }

    pub fn worker_from_env(run_id: impl Into<Arc<str>>, lane: LaneId) -> Self {
        let files = DiagnosticStream::WORKER.into_iter().filter_map(|stream| {
            let path = std::env::var_os(stream.worker_env_key()?)?;
            Some((stream, lane, PathBuf::from(path)))
        });
        Self::new(run_id, files)
    }

    /// Queue a record without waiting for disk I/O. A full queue drops only
    /// diagnostics and reports drop totals at powers of two.
    pub fn record(
        &self,
        stream: DiagnosticStream,
        lane: LaneId,
        record_type: impl Into<String>,
        mut fields: Value,
    ) {
        let Some(sender) = &self.sender else { return };
        if let Some(object) = fields.as_object_mut() {
            object.insert("lane".into(), Value::from(lane.get()));
            object.insert("run_id".into(), Value::String(self.run_id.to_string()));
            object.insert("unix_ms".into(), Value::from(Millis::wall_clock_now().0));
        } else {
            return;
        }
        let command = Command::Record {
            stream,
            lane,
            record_type: record_type.into(),
            fields,
        };
        try_enqueue(sender, &self.dropped, command);
    }

    /// Replace the latest observation without appending full state to the event history.
    pub fn snapshot(&self, lane: LaneId, mut value: Value) {
        let Some(sender) = &self.sender else { return };
        let Some(object) = value.as_object_mut() else {
            return;
        };
        object.insert("run_id".into(), Value::from(self.run_id.to_string()));
        object.insert("lane".into(), Value::from(lane.get()));
        object.insert(
            "format_version".into(),
            Value::from(DIAGNOSTIC_FORMAT_VERSION),
        );
        object.insert("unix_ms".into(), Value::from(Millis::wall_clock_now().0));
        object.insert(
            "dropped_records".into(),
            Value::from(self.dropped_records()),
        );
        try_enqueue(sender, &self.dropped, Command::Snapshot(lane, value));
    }

    pub fn dropped_records(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Wait for queued records to reach disk. Runtime emitters must use
    /// `record`, which never waits.
    pub fn flush(&self) {
        let Some(sender) = &self.sender else { return };
        let (done, flushed) = mpsc::channel();
        if sender.send(Command::Flush(done)).is_ok() {
            let _ = flushed.recv();
        }
    }
}

fn try_enqueue(sender: &SyncSender<Command>, dropped: &AtomicU64, command: Command) {
    if sender.try_send(command).is_err() {
        let total = dropped.fetch_add(1, Ordering::Relaxed) + 1;
        if total.is_power_of_two() {
            tracing::warn!(
                dropped_records = total,
                "structured diagnostic queue full or closed; records dropped"
            );
        }
    }
}

#[derive(Clone, Copy)]
enum FlushPolicy {
    EveryRecord,
    FirstThenEvery(u32),
}

struct JsonlWriter<W: Write> {
    writer: BufWriter<W>,
    sequence: u64,
    since_flush: u32,
    policy: FlushPolicy,
}

impl JsonlWriter<File> {
    fn open(path: &Path, policy: FlushPolicy) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(Self::new(super::run::open_jsonl_append(path)?, policy))
    }
}

impl<W: Write> JsonlWriter<W> {
    fn new(writer: W, policy: FlushPolicy) -> Self {
        Self {
            writer: BufWriter::with_capacity(64 * 1024, writer),
            sequence: 0,
            since_flush: 0,
            policy,
        }
    }

    fn write(&mut self, record_type: &str, mut fields: Value) -> std::io::Result<()> {
        let Some(object) = fields.as_object_mut() else {
            return Ok(());
        };
        self.sequence = self.sequence.wrapping_add(1);
        object.insert("record_type".into(), Value::String(record_type.to_owned()));
        object.insert(
            "format_version".into(),
            Value::from(DIAGNOSTIC_FORMAT_VERSION),
        );
        object.insert("sequence".into(), Value::from(self.sequence));
        let mut line = serde_json::to_vec(&fields).map_err(std::io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.since_flush = self.since_flush.saturating_add(1);
        if matches!(self.policy, FlushPolicy::EveryRecord)
            || matches!(
                record_type,
                MOVEMENT_STEP_REJECTED | MOVEMENT_ROUTE_REJECTED
            )
            || self.sequence == 1
            || matches!(self.policy, FlushPolicy::FirstThenEvery(n) if self.since_flush >= n.max(1))
        {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()?;
        self.since_flush = 0;
        Ok(())
    }
}

pub fn connection_path(state: &Path, lane: LaneId) -> PathBuf {
    state.join(format!("connection-{lane}.json"))
}

/// Write a complete private file before replacing the previous observation.
pub fn publish_snapshot(path: &Path, value: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(std::io::Error::other)?;
    publish_private_bytes(path, &bytes)
}

/// Publish a complete file using the existing same-directory replacement path.
/// Callers owning protected configuration must validate the destination first.
pub(crate) fn publish_private_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    publish_private_file(path, |file| file.write_all(bytes))
}

fn publish_private_file(
    path: &Path,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let (temp, mut file) = loop {
        let nonce = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("{}-{nonce}.tmp", std::process::id()));
        match options.open(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let result = write(&mut file);
    drop(file);
    let result = result.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn writer_loop(
    receiver: mpsc::Receiver<Command>,
    files: Vec<(DiagnosticStream, LaneId, PathBuf)>,
    dropped: &AtomicU64,
) {
    let mut snapshots = HashMap::new();
    let mut writers = HashMap::new();
    for (stream, lane, path) in files {
        if stream == DiagnosticStream::Transition {
            snapshots.insert(lane, path.with_extension("snapshot.json"));
        }
        let writer = match JsonlWriter::open(&path, stream.flush_policy()) {
            Ok(writer) => Some(writer),
            Err(error) => {
                tracing::warn!(stream=?stream, lane=%lane, path=%path.display(), %error, "structured diagnostic stream disabled because its file could not be opened");
                None
            }
        };
        writers.insert((stream, lane), writer);
    }
    process_commands(receiver, writers, snapshots, dropped);
}

// The command loop is generic over the sink so tests can inject deterministic
// write and flush failures without relying on host-specific filesystem behavior.
fn process_commands<W: Write>(
    receiver: mpsc::Receiver<Command>,
    mut writers: HashMap<(DiagnosticStream, LaneId), Option<JsonlWriter<W>>>,
    snapshots: HashMap<LaneId, PathBuf>,
    dropped: &AtomicU64,
) {
    let mut failed_snapshots = std::collections::HashSet::new();
    for command in receiver {
        match command {
            Command::Snapshot(lane, value) => {
                if let Some(path) = snapshots.get(&lane) {
                    if let Err(error) = publish_snapshot(path, &value) {
                        dropped.fetch_add(1, Ordering::Relaxed);
                        if failed_snapshots.insert(lane) {
                            tracing::warn!(%lane, %error, "snapshot publication failed; will retry");
                        }
                    } else {
                        failed_snapshots.remove(&lane);
                    }
                }
            }
            Command::Record {
                stream,
                lane,
                record_type,
                fields,
            } => {
                let Some(configured) = writers.get_mut(&(stream, lane)) else {
                    // A stream omitted from config is not a delivery failure.
                    continue;
                };
                let Some(writer) = configured else {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                if let Err(error) = writer.write(&record_type, fields) {
                    dropped.fetch_add(1, Ordering::Relaxed);
                    tracing::warn!(stream=?stream, lane=%lane, %error, "structured diagnostic stream disabled after write failure");
                    *configured = None;
                }
            }
            Command::Flush(done) => {
                for ((stream, lane), writer) in &mut writers {
                    if let Some(mut active) = writer.take() {
                        match active.flush() {
                            Ok(()) => *writer = Some(active),
                            Err(error) => {
                                tracing::warn!(stream=?stream, %lane, %error, "structured diagnostic flush failed")
                            }
                        }
                    }
                }
                let _ = done.send(());
            }
        }
    }
    for ((stream, lane), writer) in &mut writers {
        if let Some(writer) = writer
            && let Err(error) = writer.flush()
        {
            tracing::warn!(stream=?stream, %lane, %error, "structured diagnostic shutdown flush failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn atomic_publication_preserves_existing_contents_if_staged_write_fails() {
        let root = test_dir("failed-staged-write");
        let path = root.join("config.json");
        publish_private_bytes(&path, b"old complete contents").unwrap();
        let result = publish_private_file(&path, |file| {
            file.write_all(b"partial new contents")?;
            Err(std::io::Error::other("injected write failure"))
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old complete contents");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn asynchronous_writer_preserves_the_enqueued_event_time() {
        let root = test_dir("emission-time");
        let path = diagnostic_path(&root, DiagnosticStream::Network, LaneId(1));
        let mut writer = JsonlWriter::open(&path, FlushPolicy::EveryRecord).unwrap();
        writer.write("fixture", json!({"unix_ms": 42})).unwrap();
        let written: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["unix_ms"], 42);
        drop(writer);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn records_share_schema_sequence_and_flush_to_lane_specific_paths() {
        let root = test_dir("lanes");
        let lane_a = LaneId(10);
        let lane_b = LaneId(11);
        let streams: Vec<_> = DiagnosticStream::WORKER
            .into_iter()
            .chain(DiagnosticStream::PROXY)
            .collect();
        let earliest_unix_ms = Millis::wall_clock_now().0;
        let mut files: Vec<_> = streams
            .iter()
            .map(|stream| (*stream, lane_a, diagnostic_path(&root, *stream, lane_a)))
            .collect();
        files.push((
            DiagnosticStream::Network,
            lane_b,
            diagnostic_path(&root, DiagnosticStream::Network, lane_b),
        ));
        let logger = DiagnosticLogger::new("test-run", files);
        for stream in &streams {
            logger.record(
                *stream,
                lane_a,
                "run_started",
                json!({
                    "pid": 1,
                    "extension": {"example": true},
                    "record_type": "fixture-conflict",
                    "sequence": 999,
                    "format_version": 999,
                    "run_id": "fixture-conflict",
                    "unix_ms": 0,
                    "lane": 999,
                }),
            );
        }
        logger.record(
            DiagnosticStream::Navigation,
            lane_a,
            "route_selected",
            json!({"nodes": 3}),
        );
        logger.record(
            DiagnosticStream::Network,
            lane_b,
            "action_sent",
            json!({"opcode": 124}),
        );
        logger.flush();
        let latest_unix_ms = Millis::wall_clock_now().0;

        let records = |path: PathBuf| -> Vec<Value> {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        for stream in &streams {
            let stream_records = records(diagnostic_path(&root, *stream, lane_a));
            assert_eq!(stream_records[0]["record_type"], "run_started");
            assert_eq!(stream_records[0]["sequence"], 1);
            assert_eq!(stream_records[0]["format_version"], 1);
            assert_eq!(stream_records[0]["run_id"], "test-run");
            let unix_ms = stream_records[0]["unix_ms"].as_u64().unwrap();
            assert!((earliest_unix_ms..=latest_unix_ms).contains(&unix_ms));
            assert_eq!(stream_records[0]["lane"], 10);
            assert_eq!(stream_records[0]["pid"], 1);
            assert_eq!(stream_records[0]["extension"], json!({"example": true}));
            if *stream == DiagnosticStream::Navigation {
                assert_eq!(stream_records[1]["sequence"], 2);
            }
        }
        assert_eq!(
            records(diagnostic_path(&root, DiagnosticStream::Network, lane_b))[0]["lane"],
            11
        );
        drop(logger);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn file_open_failure_does_not_stop_recording_to_other_streams() {
        let root = test_dir("failure");
        let blocked = root.join("file");
        std::fs::write(&blocked, b"x").unwrap();
        let lane = LaneId(1);
        let good = diagnostic_path(&root, DiagnosticStream::Network, lane);
        let logger = DiagnosticLogger::new(
            "test-run",
            [
                (
                    DiagnosticStream::Navigation,
                    lane,
                    blocked.join("cannot-open.jsonl"),
                ),
                (DiagnosticStream::Network, lane, good.clone()),
            ],
        );
        logger.record(DiagnosticStream::Navigation, lane, "failed", json!({}));
        logger.record(
            DiagnosticStream::MovementHeartbeat,
            lane,
            "not_enabled",
            json!({}),
        );
        logger.record(
            DiagnosticStream::Network,
            lane,
            "still_works",
            json!({"metadata_only": true}),
        );
        logger.flush();
        let written = std::fs::read_to_string(good).unwrap();
        assert!(written.contains("still_works"));
        assert_eq!(logger.dropped_records(), 1);
        assert!(!written.contains("payload"));
        drop(logger);
        let _ = std::fs::remove_dir_all(root);
    }

    #[derive(Clone, Copy)]
    enum SinkFault {
        Never,
        Write,
        FlushAfter(u32),
    }

    #[derive(Default)]
    struct SinkState {
        bytes: Vec<u8>,
        flushes: u32,
    }

    #[derive(Clone)]
    struct TestSink {
        fault: SinkFault,
        state: Arc<std::sync::Mutex<SinkState>>,
    }

    impl TestSink {
        fn new(fault: SinkFault) -> Self {
            Self {
                fault,
                state: Arc::new(std::sync::Mutex::new(SinkState::default())),
            }
        }

        fn records(&self) -> Vec<Value> {
            let state = self.state.lock().unwrap();
            std::str::from_utf8(&state.bytes)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        }
    }

    impl Write for TestSink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if matches!(self.fault, SinkFault::Write) {
                return Err(std::io::Error::other("synthetic write failure"));
            }
            self.state.lock().unwrap().bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            let mut state = self.state.lock().unwrap();
            state.flushes += 1;
            if matches!(self.fault, SinkFault::FlushAfter(successes) if state.flushes > successes) {
                return Err(std::io::Error::other("synthetic flush failure"));
            }
            Ok(())
        }
    }

    // Drive the actual command loop through both sides of an explicit flush
    // barrier. It must acknowledge the barrier and keep other sinks running.
    fn run_sink_fault_case(fault: SinkFault, policy: FlushPolicy) -> (u64, Vec<Value>) {
        let faulty = TestSink::new(fault);
        let healthy = TestSink::new(SinkFault::Never);
        let lane = LaneId(1);
        let faulty_stream = DiagnosticStream::Navigation;
        let healthy_stream = DiagnosticStream::Network;
        let writers = HashMap::from([
            (
                (faulty_stream, lane),
                Some(JsonlWriter::new(faulty.clone(), policy)),
            ),
            (
                (healthy_stream, lane),
                Some(JsonlWriter::new(healthy.clone(), FlushPolicy::EveryRecord)),
            ),
        ]);
        let dropped = AtomicU64::new(0);
        let (sender, receiver) = mpsc::channel();
        let record = |stream, name: &str| Command::Record {
            stream,
            lane,
            record_type: name.into(),
            fields: json!({"metadata_only": true}),
        };
        assert!(sender.send(record(faulty_stream, "first")).is_ok());
        assert!(
            sender
                .send(record(healthy_stream, "before_barrier"))
                .is_ok()
        );
        assert!(sender.send(record(faulty_stream, "second")).is_ok());
        let (done, flushed) = mpsc::channel();
        assert!(sender.send(Command::Flush(done)).is_ok());
        assert!(sender.send(record(faulty_stream, "after_barrier")).is_ok());
        assert!(sender.send(record(healthy_stream, "after_barrier")).is_ok());
        let (done, flushed_again) = mpsc::channel();
        assert!(sender.send(Command::Flush(done)).is_ok());
        drop(sender);

        process_commands(receiver, writers, HashMap::new(), &dropped);

        assert!(flushed.try_recv().is_ok());
        assert!(flushed_again.try_recv().is_ok());
        let healthy_records = healthy.records();
        assert_eq!(healthy_records.len(), 2);
        assert_eq!(healthy_records[0]["record_type"], "before_barrier");
        assert_eq!(healthy_records[0]["sequence"], 1);
        assert_eq!(healthy_records[1]["record_type"], "after_barrier");
        assert_eq!(healthy_records[1]["sequence"], 2);
        (dropped.load(Ordering::Relaxed), faulty.records())
    }

    #[test]
    fn diagnostic_write_failure_disables_only_the_faulty_stream() {
        let (dropped, records) = run_sink_fault_case(SinkFault::Write, FlushPolicy::EveryRecord);
        // The failed write and both subsequent records are not delivered.
        assert_eq!(dropped, 3);
        assert!(records.is_empty());
    }

    #[test]
    fn diagnostic_flush_failure_disables_only_the_faulty_stream() {
        let (dropped, records) =
            run_sink_fault_case(SinkFault::FlushAfter(1), FlushPolicy::FirstThenEvery(5));
        // First record flushes, second buffers, and the explicit flush fails.
        // The following record must not be sent to this sink; its sibling still runs.
        assert_eq!(dropped, 1);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["record_type"], "first");
        assert_eq!(records[1]["record_type"], "second");
    }

    #[test]
    fn movement_stream_flushes_first_then_batches_records() {
        let root = test_dir("flush");
        let lane = LaneId(1);
        let path = diagnostic_path(&root, DiagnosticStream::MovementHeartbeat, lane);
        let mut writer = JsonlWriter::open(&path, FlushPolicy::FirstThenEvery(5)).unwrap();
        writer.write("first", json!({})).unwrap();
        for _ in 0..4 {
            writer.write("batched", json!({})).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1);
        writer.write("flush_batch", json!({})).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 6);
        drop(writer);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn rejection_flushes_prior_steps_immediately() {
        let root = test_dir("reject");
        let path = diagnostic_path(&root, DiagnosticStream::Navigation, LaneId(1));
        for rejection in [MOVEMENT_STEP_REJECTED, MOVEMENT_ROUTE_REJECTED] {
            let mut writer =
                JsonlWriter::open(&path, DiagnosticStream::Navigation.flush_policy()).unwrap();
            writer.write("run_started", json!({})).unwrap();
            writer.write("movement_step_selected", json!({})).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
            writer
                .write(rejection, json!({"reason":"NoRoute"}))
                .unwrap();
            let visible = fs::read_to_string(&path).unwrap();
            assert_eq!(visible.lines().count(), 3);
            assert!(visible.contains(rejection));
            assert!(visible.contains("NoRoute"));
            drop(writer);
            fs::remove_file(&path).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_replaces_previous_state_and_does_not_advance_event_sequence() {
        let root = test_dir("observation");
        let lane = LaneId(2);
        let path = diagnostic_path(&root, DiagnosticStream::Transition, lane);
        let logger = DiagnosticLogger::new(
            "test-run",
            [(DiagnosticStream::Transition, lane, path.clone())],
        );
        logger.snapshot(lane, json!({"revision":1}));
        let earliest_unix_ms = Millis::wall_clock_now().0;
        logger.snapshot(
            lane,
            json!({
                "revision": 2,
                "extension": {"example": true},
                "run_id": "fixture-conflict",
                "lane": 999,
                "format_version": 999,
                "unix_ms": 0,
                "dropped_records": 999,
            }),
        );
        logger.record(DiagnosticStream::Transition, lane, "test", json!({}));
        logger.flush();
        let value: Value =
            serde_json::from_slice(&fs::read(path.with_extension("snapshot.json")).unwrap())
                .unwrap();
        assert_eq!(value["revision"], 2);
        assert_eq!(value["run_id"], "test-run");
        assert_eq!(value["lane"], 2);
        assert_eq!(value["format_version"], 1);
        assert_eq!(value["dropped_records"], 0);
        assert_eq!(value["extension"], json!({"example": true}));
        let unix_ms = value["unix_ms"].as_u64().unwrap();
        assert!((earliest_unix_ms..=Millis::wall_clock_now().0).contains(&unix_ms));
        let event: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(event["sequence"], 1);
        drop(logger);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn snapshot_retries_after_failed_replacement_without_leaving_a_temp_file() {
        let root = test_dir("snapshot-retry");
        let lane = LaneId(2);
        let path = diagnostic_path(&root, DiagnosticStream::Transition, lane);
        let snap = diagnostic_snapshot_path(&root, lane);
        fs::create_dir_all(&snap).unwrap();
        let logger = DiagnosticLogger::new(
            "test-run",
            [(DiagnosticStream::Transition, lane, path.clone())],
        );
        logger.snapshot(lane, json!({"revision": 1}));
        logger.flush();
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 2);
        fs::remove_dir(&snap).unwrap();
        logger.snapshot(lane, json!({"revision": 2}));
        logger.flush();
        let result: Value = serde_json::from_slice(&fs::read(&snap).unwrap()).unwrap();
        assert_eq!(result["revision"], 2);
        assert_eq!(result["dropped_records"], 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&snap).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(logger);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn full_queue_drops_without_waiting_and_counts_records() {
        let (sender, _receiver) = mpsc::sync_channel(1);
        let dropped = AtomicU64::new(0);
        let command = || Command::Record {
            stream: DiagnosticStream::Network,
            lane: LaneId(1),
            record_type: "test".into(),
            fields: serde_json::json!({"metadata": true}),
        };
        assert!(sender.try_send(command()).is_ok());
        let started = std::time::Instant::now();
        try_enqueue(&sender, &dropped, command());
        assert!(started.elapsed() < std::time::Duration::from_millis(50));
        assert_eq!(dropped.load(Ordering::Relaxed), 1);
    }

    fn test_dir(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "wow-bot-structured-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }
}
