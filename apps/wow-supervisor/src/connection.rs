//! Observe existing session messages. Never send commands or change readiness.
use super::*;
use serde_json::{Value, json};
use std::{io::Read, time::Instant};
use tracing::field::{Field, Visit};
use wow_infra::logging::structured::{connection_path, diagnostic_snapshot_path, publish_snapshot};

#[derive(Default, Clone, Copy, PartialEq)]
pub(super) struct Session {
    player: Option<bool>,
    connected: Option<bool>,
    world: Option<bool>,
    allowed: Option<bool>,
}

impl Session {
    pub(super) fn observe(&mut self, event: &ProxyToWorker) {
        match event {
            ProxyToWorker::SessionState {
                connected,
                in_world,
            } => {
                self.connected = Some(*connected);
                self.world = Some(*connected && *in_world);
            }
            ProxyToWorker::OwnershipChanged(owner) => {
                self.player = Some(owner.player_present);
                self.allowed = Some(owner.bot_allowed);
            }
            _ => {}
        }
    }

    fn status(self, listeners: bool, worker: bool, stopped: bool) -> &'static str {
        if stopped {
            "stopped"
        } else if !listeners {
            "waiting_for_listeners"
        } else if !worker {
            "worker_unavailable"
        } else if self.player != Some(true) {
            "waiting_for_player"
        } else if self.world != Some(true) {
            "waiting_for_world"
        } else {
            "player_in_world"
        }
    }
}

// The existing proxy emits a structured event before parsing a local command.
// Save only known verbs. Never persist arguments, chat text or account names.
#[derive(Default, Clone)]
pub(super) struct Commands(Arc<std::sync::Mutex<Evidence>>);

#[derive(Default)]
struct Evidence {
    commands: HashMap<String, Value>,
    // Realm selection has no lane identifier. Keep it process-wide.
    auth_count: u64,
    last_auth: Option<u64>,
}

#[derive(Default)]
struct Receipt {
    message: String,
    account: String,
    verb: String,
}
impl Visit for Receipt {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => self.message = format!("{value:?}"),
            "account" => self.account = format!("{value:?}").to_uppercase(),
            "command" => {
                let text = format!("{value:?}").to_ascii_lowercase();
                let mut words = text.split_whitespace();
                self.verb = match (words.next(), words.next()) {
                    (
                        Some(".bot"),
                        Some(
                            v @ ("on" | "off" | "auto" | "status" | "help" | "quest" | "clear"
                            | "forget"),
                        ),
                    ) => format!(".bot {v}"),
                    (Some(".log"), _) => ".log".into(),
                    _ => ".bot".into(),
                }
            }
            _ => {}
        }
    }
}
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Commands {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let meta = event.metadata();
        if meta.target() != "wow_proxy::runtime"
            || (meta.fields().field("command").is_none()
                && meta.fields().field("address").is_none())
        {
            return;
        }
        let mut receipt = Receipt::default();
        event.record(&mut receipt);
        if receipt.message == "selected downstream realm address" {
            let mut evidence = self.0.lock().unwrap();
            evidence.auth_count += 1;
            evidence.last_auth = Some(Millis::wall_clock_now().0);
        } else if receipt.message == "local proxy chat command received" {
            self.0.lock().unwrap().commands.insert(
                receipt.account,
                json!({"verb":receipt.verb,"unix_ms":Millis::wall_clock_now().0}),
            );
        }
    }
}

// Reuse the existing periodically published worker observation. A transport
// heartbeat alone can remain fresh while the lane engine is stalled.
#[derive(Default)]
struct EngineEvidence {
    checked: Option<Instant>,
    observed_unix_ms: Option<u64>,
    pending: Option<oneshot::Receiver<Option<u64>>>,
}

impl EngineEvidence {
    fn refresh(
        &mut self,
        now: Instant,
        path: &Path,
        run: &str,
        lane: LaneId,
        generation: WorkerGeneration,
    ) {
        if let Some(receiver) = &mut self.pending {
            match receiver.try_recv() {
                Ok(observed) => self.observed_unix_ms = observed,
                Err(oneshot::error::TryRecvError::Empty) => return,
                Err(oneshot::error::TryRecvError::Closed) => self.observed_unix_ms = None,
            }
            self.pending = None;
        }
        if self
            .checked
            .is_some_and(|last| now.saturating_duration_since(last) < Duration::from_secs(2))
        {
            return;
        }
        self.checked = Some(now);
        let (tx, rx) = oneshot::channel();
        self.pending = Some(rx);
        let path = path.to_owned();
        let run = run.to_owned();
        // At most one outstanding read per lane. A delayed diagnostic file
        // must not delay control signals or republish old evidence as fresh.
        tokio::task::spawn_blocking(move || {
            let observed = File::open(path).ok().and_then(|file| {
                // Same bounded retained snapshot as portable CLI, never a
                // source of movement or gameplay authority.
                let report: Value = serde_json::from_reader(file.take(16 * 1024 * 1024)).ok()?;
                snapshot_timestamp(&report, &run, lane, generation)
            });
            let _ = tx.send(observed);
        });
    }

    fn fresh(&self, now_unix_ms: u64) -> bool {
        self.observed_unix_ms
            .and_then(|seen| now_unix_ms.checked_sub(seen))
            .is_some_and(|age| age <= 5000)
    }

    fn current_generation_observed(&self) -> bool {
        self.observed_unix_ms.is_some()
    }
}

fn snapshot_timestamp(
    report: &Value,
    run: &str,
    lane: LaneId,
    generation: WorkerGeneration,
) -> Option<u64> {
    (report["format_version"] == 1
        && report["run_id"] == run
        && report["lane"] == lane.get()
        && report["worker"] == generation.get())
    .then(|| report["unix_ms"].as_u64())
    .flatten()
}

struct Lane {
    account: String,
    engine_evidence: EngineEvidence,
    last: Value,
    written: Option<Instant>,
    alert_at: Option<Instant>,
}
pub(super) struct Monitor {
    attended: bool,
    endpoint: String,
    base: Value,
    lanes: HashMap<LaneId, Lane>,
    commands: Commands,
}

fn alert_deadline(attended: bool, status: &str, now: Instant) -> Option<Instant> {
    (attended && matches!(status, "waiting_for_player" | "waiting_for_world"))
        .then(|| now + Duration::from_secs(30))
}

impl Monitor {
    pub(super) fn new(config: &AppConfig, attended: bool, run: &str, commands: Commands) -> Self {
        let proxy = &config.proxy;
        let endpoint = proxy
            .auth_bind
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse().ok())
            .map(|port| upstream_endpoint(&proxy.advertise_host, port))
            .unwrap_or_else(|| proxy.auth_bind.clone());
        let base = json!({"format_version":1,"run_id":run,"attended_only":attended,"expected_realmlist":endpoint,
            "listeners":{"auth":proxy.auth_bind,"configured_world":proxy.world_bind,"transparent_world":proxy.transparent_world_bind}});
        let lanes = config
            .accounts
            .iter()
            .filter(|a| a.enabled)
            .map(|a| {
                (
                    a.lane,
                    Lane {
                        account: a.account_name.to_uppercase(),
                        last: Value::Null,
                        engine_evidence: EngineEvidence::default(),
                        written: None,
                        alert_at: None,
                    },
                )
            })
            .collect();
        Self {
            attended,
            endpoint,
            base,
            lanes,
            commands,
        }
    }
    pub(super) fn announce(&self) {
        tracing::info!(listeners=%self.base["listeners"],attended_only=self.attended,realmlist=%self.endpoint,"Listeners ready. Player login is separate from worker readiness.");
        if self.attended {
            eprintln!(
                "ATTENDED MODE: In-game commands require a configured player login. Set realmlist {} and log in through the bot. Check wowctl --lane <number> connection status --json.",
                self.endpoint
            );
        }
    }
    pub(super) fn update(
        &mut self,
        paths: &AppPaths,
        routes: &HashMap<LaneId, Arc<LaneIo>>,
        listeners: bool,
        stopped: bool,
    ) {
        for (&id, lane) in &mut self.lanes {
            let Some(route) = routes.get(&id) else {
                continue;
            };
            let session = *route.connection.lock().unwrap();
            let now = Instant::now();
            let transport_ready = !stopped && route.transport_ready(now);
            if !stopped {
                lane.engine_evidence.refresh(
                    now,
                    &diagnostic_snapshot_path(&paths.logs, id),
                    self.base["run_id"].as_str().unwrap_or_default(),
                    id,
                    route.generation,
                );
            }
            let engine_observed = !stopped && lane.engine_evidence.current_generation_observed();
            let engine_fresh = !stopped && lane.engine_evidence.fresh(Millis::wall_clock_now().0);
            let worker = transport_ready && engine_fresh;
            let status = session.status(listeners, worker, stopped);
            let (auth_count, last_auth, command) = {
                let evidence = self.commands.0.lock().unwrap();
                (
                    evidence.auth_count,
                    evidence.last_auth,
                    evidence.commands.get(&lane.account).cloned(),
                )
            };
            if lane.last["status"] != status {
                tracing::info!(lane=%id,status,worker_ready=worker,player=?session.player,in_world=?session.world,bot_allowed=?session.allowed,"Player connection status");
                lane.alert_at = alert_deadline(self.attended, status, now);
            }
            if lane.alert_at.is_some_and(|deadline| now >= deadline) {
                lane.alert_at = None;
                if status == "waiting_for_player" {
                    tracing::error!(lane=%id,realmlist=%self.endpoint,process_auth_count=auth_count,"No configured player bridge confirmed. Check the realmlist and account. If authentication succeeded, check the configured world port and reconnect.");
                } else {
                    tracing::warn!(lane=%id,"Player attached but world entry is unconfirmed. Check character login.");
                }
            }
            let mut report = json!({"lane":id.get(),"status":status,"listeners_ready":listeners,"worker_ready":worker,
                "worker_startup_ready":route.worker_lifecycle.borrow().ready_for(Some(route.generation)),"worker_transport_ready":transport_ready,"worker_generation":route.generation.get(),
                "engine_snapshot_current_generation_observed":engine_observed,"engine_snapshot_fresh":engine_fresh,"engine_snapshot_unix_ms":lane.engine_evidence.observed_unix_ms,
                "process_auth_count":auth_count,"process_last_auth_unix_ms":last_auth,
                "player_bridge":session.player,"session_connected":session.connected,"in_world":session.world,"bot_allowed":session.allowed,
                "configured_account_matched":session.player.filter(|p|*p),"player_authentication_confirmed":session.player.filter(|p|*p),
                "transparent_route":session.player.filter(|p|*p).map(|_|false),"last_local_command":command});
            if report == lane.last
                && lane
                    .written
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            {
                continue;
            }
            lane.last = report.clone();
            lane.written = Some(Instant::now());
            report
                .as_object_mut()
                .unwrap()
                .extend(self.base.as_object().unwrap().clone());
            report["unix_ms"] = json!(Millis::wall_clock_now().0);
            if let Err(error) = publish_snapshot(&connection_path(&paths.state, id), &report) {
                tracing::error!(lane=%id,%error,"Cannot publish connection diagnostics");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;
    #[test]
    fn connection_alert_only_for_attended_waits() {
        let now = Instant::now();
        assert_eq!(
            alert_deadline(true, "waiting_for_player", now),
            Some(now + Duration::from_secs(30))
        );
        assert!(alert_deadline(false, "waiting_for_player", now).is_none());
        assert!(alert_deadline(true, "player_in_world", now).is_none());
    }
    #[test]
    fn connection_receipt_is_scoped_and_omits_arguments() {
        let commands = Commands::default();
        let subscriber = tracing_subscriber::registry().with(commands.clone());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target:"wow_proxy::runtime",address=%"example:8086","selected downstream realm address");
            tracing::info!(target:"wow_proxy::runtime",account=%"example",command=%".bot on private", "local proxy chat command received");
            tracing::info!(target:"wow_proxy::runtime",account=%"example",command=".bot off","bot automation disabled");
        });
        let saved = commands.0.lock().unwrap();
        assert_eq!(saved.auth_count, 1);
        assert!(saved.last_auth.is_some());
        assert_eq!(saved.commands["EXAMPLE"]["verb"], ".bot on");
        assert!(!saved.commands["EXAMPLE"].to_string().contains("private"));
    }
    #[test]
    fn worker_snapshot_evidence_is_scoped_to_the_current_lane_and_generation() {
        let snapshot = json!({"format_version":1,"run_id":"run","lane":1,"worker":3,"unix_ms":100});
        assert_eq!(
            snapshot_timestamp(&snapshot, "run", LaneId(1), WorkerGeneration(3)),
            Some(100)
        );
        assert!(snapshot_timestamp(&snapshot, "next", LaneId(1), WorkerGeneration(3)).is_none());
        assert!(snapshot_timestamp(&snapshot, "run", LaneId(2), WorkerGeneration(3)).is_none());
        assert!(snapshot_timestamp(&snapshot, "run", LaneId(1), WorkerGeneration(4)).is_none());
        let evidence = EngineEvidence {
            checked: Some(Instant::now()),
            observed_unix_ms: Some(100),
            pending: None,
        };
        assert!(evidence.fresh(5100));
        assert!(!evidence.fresh(5101));
        assert!(!evidence.fresh(99));
        assert!(!EngineEvidence::default().fresh(100));
        assert!(evidence.current_generation_observed());
        assert!(!EngineEvidence::default().current_generation_observed());
    }

    #[test]
    fn connection_headless_world_does_not_imply_player() {
        let mut s = Session::default();
        s.observe(&ProxyToWorker::SessionState {
            connected: true,
            in_world: true,
        });
        assert_eq!(s.status(true, true, false), "waiting_for_player");
        s.player = Some(true);
        assert_eq!(s.status(true, true, false), "player_in_world");
        s.observe(&ProxyToWorker::SessionState {
            connected: false,
            in_world: true,
        });
        assert_eq!(s.status(true, true, false), "waiting_for_world");
        assert_eq!(s.status(false, false, true), "stopped");
    }
}
