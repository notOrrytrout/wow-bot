mod connection;
#[cfg(unix)]
mod operator;
mod receipts;
use anyhow::{Context, Result, bail};
use local_ip_address::local_ip;
#[cfg(not(target_os = "macos"))]
use rfd::FileDialog;
use std::{
    collections::HashMap,
    env,
    fs::{File, OpenOptions},
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::{Mutex, mpsc, oneshot, watch},
    task::JoinSet,
};
use tracing_subscriber::EnvFilter;
use wow_control_proto::{
    ProxyToWorker, SupervisorCommand, SupervisorWire, WorkerEvent, WorkerToProxy, WorkerWire,
    net::{read_frame, write_frame},
};
use wow_domain::{AccountId, LaneId, WorkerGeneration, time::Millis};
use wow_infra::config::{
    app::{
        AccountConfig, AppConfig, DEFAULT_LOOPBACK_HOST, DEFAULT_PROXY_AUTH_PORT,
        DEFAULT_PROXY_BIND_HOST, DEFAULT_PROXY_WORLD_PORT, DEFAULT_TRANSPARENT_WORLD_PORT,
    },
    data_dir::AppPaths,
    startup_paths::{
        RuntimePathProblem, detect_runtime_data_root, repair_runtime_paths, select_explicit_config,
    },
};
use wow_infra::logging::structured::{DiagnosticStream, diagnostic_path};
use wow_infra::memory::durable::{MemoryNamespace, WorkerMemoryConfig};
use wow_proxy::{
    commands::bot::{self, TerminalBotInput},
    configured_session::WorkerLifecycle,
    runtime::{ManagedLane, ProxyAccountConfig, ProxyRuntimeConfig, TerminalBotCommand},
};

#[derive(Clone)]
struct TeeMakeWriter {
    file: Arc<std::sync::Mutex<File>>,
}

impl TeeMakeWriter {
    fn new(file: File) -> Self {
        Self {
            file: Arc::new(std::sync::Mutex::new(file)),
        }
    }
}

struct TeeWriter {
    file: Arc<std::sync::Mutex<File>>,
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for TeeMakeWriter {
    type Writer = TeeWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TeeWriter {
            file: self.file.clone(),
        }
    }
}

impl Write for TeeWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut stderr = io::stderr().lock();
        stderr.write_all(buf)?;
        if let Ok(mut file) = self.file.lock() {
            file.write_all(buf)?;
            file.flush()?;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()?;
        if let Ok(mut file) = self.file.lock() {
            file.flush()?;
        }
        Ok(())
    }
}

fn init_logging(app_paths: &AppPaths, commands: connection::Commands) -> Result<PathBuf> {
    let path = app_paths.logs.join("wow-bot.log");
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("open runtime log {}", path.display()))?;
    use tracing_subscriber::prelude::*;
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(TeeMakeWriter::new(file))
        .finish()
        .with(commands)
        .init();
    Ok(path)
}

#[derive(Debug)]
struct WorkerDisconnect {
    lane: LaneId,
    generation: WorkerGeneration,
    message: String,
}

struct LaneIo {
    receipts: Arc<receipts::Receipts>,
    worker_to_proxy: mpsc::Sender<WorkerToProxy>,
    worker_lifecycle: watch::Sender<WorkerLifecycle>,
    proxy_to_worker: Mutex<Option<mpsc::Receiver<ProxyToWorker>>>,
    commands: Mutex<Option<mpsc::Receiver<SupervisorCommand>>>,
    command_tx: mpsc::Sender<SupervisorCommand>,
    connection: std::sync::Mutex<connection::Session>,
    last_heartbeat: std::sync::Mutex<Option<std::time::Instant>>,
    generation: WorkerGeneration,
}

impl LaneIo {
    fn record_worker_event(&self, event: &WorkerEvent, lane: LaneId, now: std::time::Instant) {
        let mut heartbeat = self.last_heartbeat.lock().unwrap();
        let lifecycle = *self.worker_lifecycle.borrow();
        if !lifecycle.live_for(Some(self.generation)) {
            return;
        }
        match event {
            WorkerEvent::Ready {
                lane: id,
                generation,
            } if *id == lane && *generation == self.generation => {
                self.worker_lifecycle
                    .send_replace(WorkerLifecycle::Ready(self.generation));
                *heartbeat = Some(now);
            }
            WorkerEvent::Heartbeat {
                lane: id,
                generation,
            } if *id == lane
                && *generation == self.generation
                && lifecycle.ready_for(Some(self.generation)) =>
            {
                *heartbeat = Some(now);
            }
            WorkerEvent::Failed {
                lane: id,
                generation,
                ..
            }
            | WorkerEvent::Stopped {
                lane: id,
                generation,
            } if *id == lane && *generation == self.generation => {
                self.worker_lifecycle
                    .send_replace(WorkerLifecycle::Retired(self.generation));
                self.receipts.lost(lane, self.generation);
                *heartbeat = None;
            }
            _ => {}
        }
    }

    /// Readiness requires a fresh heartbeat on this generation's open route.
    /// Missing evidence withdraws readiness; it does not retire a worker.
    fn transport_ready(&self, now: std::time::Instant) -> bool {
        let heartbeat = self.last_heartbeat.lock().unwrap();
        self.worker_lifecycle
            .borrow()
            .ready_for(Some(self.generation))
            && !self.command_tx.is_closed()
            && heartbeat
                .is_some_and(|last| now.saturating_duration_since(last) <= Duration::from_secs(15))
    }

    fn retire(&self) {
        let mut heartbeat = self.last_heartbeat.lock().unwrap();
        self.worker_lifecycle
            .send_replace(WorkerLifecycle::Retired(self.generation));
        *heartbeat = None;
    }
}

#[derive(Clone)]
struct TerminalRoute {
    character: String,
    lane: LaneId,
    sender: mpsc::Sender<TerminalBotCommand>,
}

#[derive(Clone)]
struct Args {
    config: Option<PathBuf>,
    worker_bin: Option<PathBuf>,
    data_root: Option<PathBuf>,
    attended_only: bool,
    #[cfg(unix)]
    enable_debug_actions: bool,
}
fn args() -> Result<Args> {
    let mut config = None;
    let mut worker_bin = None;
    let mut data_root = None;
    let mut attended_only = false;
    #[cfg(unix)]
    let mut enable_debug_actions = false;
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--config" => {
                config = Some(PathBuf::from(
                    it.next().context("--config requires a path")?,
                ))
            }
            "--worker-bin" => {
                worker_bin = Some(PathBuf::from(
                    it.next().context("--worker-bin requires a path")?,
                ))
            }
            "--data-root" => {
                data_root = Some(PathBuf::from(
                    it.next().context("--data-root requires a path")?,
                ))
            }
            "--attended-only" => attended_only = true,
            #[cfg(unix)]
            "--enable-debug-actions" => enable_debug_actions = true,
            "--help" | "-h" => {
                println!(
                    "usage: wow-bot-supervisor [--config path] [--worker-bin path] [--data-root path]"
                );
                #[cfg(unix)]
                println!(
                    "--enable-debug-actions allows typed commands on the local operator socket"
                );
                println!("--attended-only waits for a normal client login; no automatic bot login");
                println!("default config and writable bot data are stored in <repo>/wow-bot-data");
                println!("set WOW_BOT_HOME to override the repo-local bot-owned data directory");
                std::process::exit(0);
            }
            other => bail!("unknown argument {other}"),
        }
    }
    Ok(Args {
        config,
        worker_bin,
        data_root,
        attended_only,
        #[cfg(unix)]
        enable_debug_actions,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = args()?;
    let app_paths = AppPaths::discover().map_err(anyhow::Error::msg)?;
    app_paths.ensure().map_err(anyhow::Error::msg)?;
    let commands = connection::Commands::default();
    let runtime_log = init_logging(&app_paths, commands.clone())?;
    let run_id = format!("{}-{}", Millis::wall_clock_now().0, std::process::id());
    tracing::info!(runtime_log=%runtime_log.display(), action_logs=%app_paths.logs.display(), "logging initialized");
    let config_path = if let Some(path) = &args.config {
        select_explicit_config(
            path.clone(),
            io::stdin().is_terminal(),
            |candidate, reason| {
                println!("Invalid configuration file {candidate:?}: {reason}.");
                prompt_line("Configuration file path [Enter = Cancel]: ")
            },
        )?
    } else {
        let workspace = env::current_dir()
            .ok()
            .as_deref()
            .and_then(wow_infra::config::data_dir::find_workspace_root)
            .or_else(|| {
                let executable = env::current_exe().ok()?;
                wow_infra::config::data_dir::find_workspace_root(executable.parent()?)
            })
            .or_else(|| wow_infra::config::data_dir::find_workspace_root(app_paths.root.parent()?));
        default_config_path(&app_paths, workspace.as_deref())
    };
    let source_is_toml = config_path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("toml"));
    let (mut config, created, persistence_path) = if source_is_toml {
        (
            wow_infra::config::source::load_toml(&config_path)?,
            false,
            app_paths.config.clone(),
        )
    } else if args.config.is_some() {
        (
            AppConfig::load(&config_path).map_err(anyhow::Error::msg)?,
            false,
            config_path.clone(),
        )
    } else {
        let (config, created) =
            AppConfig::load_or_create(&config_path).map_err(anyhow::Error::msg)?;
        (config, created, config_path.clone())
    };
    config.runtime.data_dir = app_paths.root.clone();
    if created {
        tracing::info!(config=%config_path.display(), data_root=%app_paths.root.display(), "created first-run configuration in bot-owned storage");
    }
    if persistence_path != config_path {
        tracing::info!(config=%config_path.display(), "loaded user TOML configuration and resolved bot roster");
    }
    let corrected_paths =
        ensure_runtime_data(&mut config, &persistence_path, args.data_root.as_deref())?;
    if corrected_paths && source_is_toml {
        println!(
            "Using the corrected AzerothCore paths for this start. Update {:?} to keep them.",
            config_path
        );
    }
    prepare_runtime_asset_manifest(&config, &app_paths)?;
    ensure_interactive_setup(&mut config, &persistence_path, created)?;
    // Setup and explicitly corrected paths persist themselves. Do not rewrite
    // an existing user configuration merely because the supervisor restarted.
    // Retain the previous Unix private-file protection without changing content.
    #[cfg(unix)]
    if !source_is_toml {
        wow_infra::security::paths::secure_private_file(&persistence_path)
            .context("ensure private supervisor configuration")?;
    }
    config.validate().map_err(anyhow::Error::msg)?;
    // Each managed worker verifies its own dedicated memory backend
    // asynchronously. Required lanes do not emit Ready or admit gameplay
    // until actual verification; a pending database must not block the
    // supervisor's independent listener/control setup.
    // Per-session auth/world connections provide actual upstream evidence.
    // An optional preflight probe must not hold supervisor control startup.
    let worker_bin = resolve_worker_bin(args.worker_bin).await?;

    let listener = TcpListener::bind(&config.runtime.control_bind)
        .await
        .with_context(|| {
            format!(
                "bind worker control listener {}",
                config.runtime.control_bind
            )
        })?;
    let actual_control_bind = listener
        .local_addr()
        .context("get worker listener address")?;
    let worker_control_endpoint = local_worker_endpoint(actual_control_bind).to_string();
    tracing::info!(bind=%actual_control_bind, "worker control listener ready");

    let receipts = Arc::new(receipts::Receipts::default());
    let mut managed = Vec::new();
    let mut lane_io = HashMap::<LaneId, Arc<LaneIo>>::new();
    let mut terminal_routes = HashMap::<String, Vec<TerminalRoute>>::new();
    for account in &config.accounts {
        let generation = WorkerGeneration(1);
        let (worker_lifecycle, worker_lifecycle_rx) = watch::channel(if account.enabled {
            WorkerLifecycle::Starting(generation)
        } else {
            WorkerLifecycle::Unavailable
        });
        let worker_channels = account.enabled.then(|| {
            let (w2p_tx, w2p_rx) = mpsc::channel(config.runtime.worker_queue);
            let (p2w_tx, p2w_rx) = mpsc::channel(config.runtime.worker_queue);
            let (cmd_tx, cmd_rx) = mpsc::channel(config.runtime.worker_queue);
            (w2p_tx, w2p_rx, p2w_tx, p2w_rx, cmd_tx, cmd_rx)
        });
        let (terminal_tx, terminal_rx) = mpsc::channel(16);
        if account.enabled && !account.character.trim().is_empty() {
            terminal_routes
                .entry(account.character.to_ascii_lowercase())
                .or_default()
                .push(TerminalRoute {
                    character: account.character.clone(),
                    lane: account.lane,
                    sender: terminal_tx,
                });
        }
        let (worker_rx, worker_tx, supervisor_tx) =
            if let Some((w2p_tx, w2p_rx, p2w_tx, p2w_rx, cmd_tx, cmd_rx)) = worker_channels {
                lane_io.insert(
                    account.lane,
                    Arc::new(LaneIo {
                        receipts: receipts.clone(),
                        worker_to_proxy: w2p_tx,
                        worker_lifecycle,
                        proxy_to_worker: Mutex::new(Some(p2w_rx)),
                        commands: Mutex::new(Some(cmd_rx)),
                        command_tx: cmd_tx.clone(),
                        connection: Default::default(),
                        last_heartbeat: Default::default(),
                        generation,
                    }),
                );
                (Some(w2p_rx), Some(p2w_tx), cmd_tx)
            } else {
                // Manual-only accounts have no worker command receiver.
                (None, None, mpsc::channel(1).0)
            };
        managed.push(ManagedLane {
            config: ProxyAccountConfig {
                account: account.account,
                lane: account.lane,
                worker: account.enabled.then_some(generation),
                account_name: account.account_name.clone(),
                bot_id: effective_bot_id(account).to_owned(),
                password: account.password.clone(),
                character: (!account.character.trim().is_empty())
                    .then(|| account.character.clone()),
                memory_database_url_env: config.memory.database_url_env.clone(),
                debug_enabled: config.debug.enabled,
            },
            worker_rx,
            worker_tx,
            worker_lifecycle: worker_lifecycle_rx,
            supervisor_tx,
            terminal_commands: terminal_rx,
        });
    }
    if managed.is_empty() {
        bail!("no accounts are configured");
    }

    let routes = Arc::new(lane_io);
    let accept_routes = routes.clone();
    let worker_shutdown = Arc::new(AtomicBool::new(false));
    let accept_worker_shutdown = worker_shutdown.clone();
    let (worker_disconnect_tx, mut worker_disconnect_rx) = mpsc::unbounded_channel();
    let (stop_accept, accept_stop) = oneshot::channel();
    let (shutdown_workers, shutdown_rx) = watch::channel(false);

    let mut accept_task = tokio::spawn(accept_workers(
        listener,
        accept_routes,
        worker_disconnect_tx,
        accept_worker_shutdown,
        shutdown_rx,
        accept_stop,
    ));

    let runtime_paths = config.runtime.runtime_data.resolved();
    let transport_routes = app_paths.root.join("transports.json");
    let worker_memory = config
        .accounts
        .iter()
        .filter(|account| account.enabled)
        .map(|account| {
            (
                account.lane,
                WorkerMemoryConfig {
                    config: config.memory.clone(),
                    namespace: MemoryNamespace::configured(
                        &config.upstream,
                        account,
                        effective_bot_id(account),
                    ),
                },
            )
        })
        .collect::<HashMap<_, _>>();
    let launch = WorkerLaunch {
        path: &worker_bin,
        control: &worker_control_endpoint,
        dbc_dir: &runtime_paths.dbc,
        maps_dir: &runtime_paths.maps,
        mmaps_dir: &runtime_paths.mmaps,
        vmaps_dir: &runtime_paths.vmaps,
        transport_routes: &transport_routes,
        runtime_tuning: &config.runtime.runtime_tuning,
        memory: &worker_memory,
        development: &wow_infra::development::DevelopmentStore::configured(
            app_paths.state.clone(),
            &config.upstream,
        ),
        log_dir: &app_paths.logs,
        run_id: &run_id,
    };
    let mut worker_logs = JoinSet::new();
    let mut children = Vec::new();
    let lanes = config.accounts.iter().filter(|a| a.enabled).map(|a| a.lane);
    if let Err(error) = start_workers(&mut children, lanes, |lane| {
        spawn_worker(&launch, lane, WorkerGeneration(1), &mut worker_logs)
    }) {
        shutdown_workers.send_replace(true);
        rollback_worker_startup(
            &worker_shutdown,
            stop_accept,
            accept_task,
            &mut children,
            &mut worker_logs,
        )
        .await;
        return Err(error);
    }

    // StartLane reaches each bounded lane queue before other producers are
    // exposed. A worker still needs an authoritative world entry to act.
    for (&lane, route) in routes.iter() {
        let _ = route
            .command_tx
            .send(SupervisorCommand::StartLane(lane))
            .await;
    }

    #[cfg(unix)]
    let _operator = operator::listen_with_receipts(
        &app_paths.state,
        &run_id,
        &config,
        &terminal_routes,
        routes
            .iter()
            .map(|(&lane, route)| {
                (
                    lane,
                    operator::WorkerRoute {
                        commands: route.command_tx.clone(),
                        generation: route.generation,
                    },
                )
            })
            .collect(),
        args.enable_debug_actions,
        receipts,
    )
    .map_err(|e| tracing::warn!(%e,"local controls unavailable"))
    .ok();
    let mut monitor = connection::Monitor::new(&config, args.attended_only, &run_id, commands);
    let proxy = ProxyRuntimeConfig {
        attended_only: args.attended_only,
        auth_bind: config.proxy.auth_bind.clone(),
        world_bind: config.proxy.world_bind.clone(),
        transparent_world_bind: config.proxy.transparent_world_bind.clone(),
        advertise_host: config.proxy.advertise_host.clone(),
        upstream_auth_host: config.upstream.auth_host.clone(),
        upstream_auth_port: config.upstream.auth_port,
        upstream_world_host: config.upstream.world_host.clone(),
        upstream_world_port: config.upstream.world_port,
        realm_name: config.upstream.realm_name.clone(),
        handshake_timeout: Duration::from_millis(config.runtime.handshake_timeout_ms),
        max_pre_auth_connections: config.proxy.max_pre_auth_connections,
        max_pre_auth_connections_per_ip: config.proxy.max_pre_auth_connections_per_ip,
        warden_client_image: config.proxy.warden_client_image.clone(),
        log_dir: app_paths.logs.clone(),
        run_id,
    };
    let (proxy_ready_tx, mut proxy_ready_rx) = oneshot::channel();
    let mut proxy_task = tokio::spawn(wow_proxy::runtime::run_with_readiness(
        proxy,
        managed,
        Some(proxy_ready_tx),
    ));
    let mut proxy_ready = false;
    let mut readiness_pending = true;
    let mut readiness_published = false;
    let mut marker_attempted_for_readiness = false;
    let readiness_path = app_paths.state.join("supervisor-ready");
    #[cfg(unix)]
    let operator_available = _operator.is_some();
    #[cfg(not(unix))]
    let operator_available = true;

    tracing::info!(accounts = routes.len(), "wow-bot runtime started");
    let terminal_task = if io::stdin().is_terminal() {
        Some(tokio::spawn(async move {
            if let Err(error) = run_terminal_commands(terminal_routes).await {
                tracing::error!(error = %error, "terminal commands unavailable");
            }
        }))
    } else {
        None
    };

    enum StopReason {
        Proxy(std::result::Result<Result<()>, tokio::task::JoinError>),
        Accept(std::result::Result<Result<()>, tokio::task::JoinError>),
        Signal(&'static str),
        WorkerExited(LaneId, ExitStatus),
        WorkerConnectionEnded(String),
        WorkerMonitorFailed(std::io::Error),
    }

    let mut worker_check = tokio::time::interval(Duration::from_millis(500));
    worker_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let shutdown_signal = shutdown_signal();
    tokio::pin!(shutdown_signal);
    let mut failed_workers = JoinSet::new();
    // Cleanup failures remain relevant even when other lanes stay healthy.
    let mut cleanup_failed = false;
    let stop_reason = loop {
        tokio::select! {
            result = &mut proxy_ready_rx, if readiness_pending && !proxy_ready => {
                proxy_ready = result.is_ok();
                if proxy_ready { monitor.announce(); } else {
                    readiness_pending = false;
                }
            }
            result = &mut proxy_task => break StopReason::Proxy(result),
            result = &mut accept_task => break StopReason::Accept(result),
            signal = &mut shutdown_signal => break StopReason::Signal(signal),
            message = worker_disconnect_rx.recv() => match message {
                Some(disconnect) => {
                    if routes.get(&disconnect.lane).is_some_and(|route| route.generation == disconnect.generation)
                        && retire_worker_lane(disconnect.lane, &routes, &mut children, &mut failed_workers).await
                    {
                        tracing::error!(lane=%disconnect.lane, detail=%disconnect.message, "worker connection lost; lane disabled");
                        if children.is_empty() {
                            break StopReason::WorkerConnectionEnded(disconnect.message);
                        }
                    }
                },
                None => break StopReason::WorkerMonitorFailed(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "worker disconnect monitor stopped",
                )),
            },
            result = failed_workers.join_next(), if !failed_workers.is_empty() => {
                cleanup_failed |= result.is_some_and(retired_worker_cleanup_failed);
            }
            _ = worker_check.tick() => match exited_worker(&mut children) {
                Ok(Some((lane, status))) => {
                    retire_worker_lane(lane, &routes, &mut children, &mut failed_workers).await;
                    tracing::error!(%lane, %status, "worker exited; lane disabled");
                    if children.is_empty() {
                        break StopReason::WorkerExited(lane, status);
                    }
                },
                Ok(None) => {
                    monitor.update(&app_paths, &routes, proxy_ready, false);
                    let all_ready = proxy_ready && operator_available
                        && routes.values().all(|route| route.transport_ready(std::time::Instant::now()));
                    // The marker is a current all-lane transport readiness
                    // claim, not a permanent historical startup receipt.
                    if !all_ready {
                        marker_attempted_for_readiness = false;
                    }
                    if all_ready && !readiness_published && !marker_attempted_for_readiness {
                        marker_attempted_for_readiness = true;
                        match std::fs::write(&readiness_path, format!("{}\n", std::process::id())) {
                            Ok(()) => readiness_published = true,
                            Err(error) => tracing::warn!(%error, "could not publish supervisor readiness"),
                        }
                    } else if !all_ready && readiness_published {
                        match remove_owned_readiness_marker(&readiness_path) {
                            Ok(()) => readiness_published = false,
                            Err(error) => tracing::warn!(%error, "could not withdraw supervisor readiness"),
                        }
                    }
                },
                Err(error) => break StopReason::WorkerMonitorFailed(error),
            }
        }
    };

    monitor.update(&app_paths, &routes, false, true);
    worker_shutdown.store(true, Ordering::Release);
    if readiness_published && let Err(error) = remove_owned_readiness_marker(&readiness_path) {
        tracing::warn!(%error, "could not withdraw supervisor readiness");
    }
    #[cfg(unix)]
    drop(_operator);
    if let Some(task) = terminal_task {
        let _ = cancel_task(task).await;
    }
    // A full ordinary queue cannot prevent a graceful shutdown frame from
    // reaching a healthy lane. The writer observes this latch independently.
    shutdown_workers.send_replace(true);
    if !matches!(&stop_reason, StopReason::Proxy(_)) {
        let _ = cancel_task(proxy_task).await;
    }
    let _ = stop_accept.send(());
    if !matches!(&stop_reason, StopReason::Accept(_))
        && let Err(error) = accept_task
            .await
            .context("join worker accept task")
            .and_then(|result| result)
    {
        tracing::error!(%error, "worker accept cleanup failed");
        cleanup_failed = true;
    }
    let graceful = matches!(&stop_reason, StopReason::Signal(_));
    cleanup_failed |= !reap_workers(&mut children, graceful).await;
    while let Some(result) = failed_workers.join_next().await {
        cleanup_failed |= retired_worker_cleanup_failed(result);
    }
    worker_logs.shutdown().await;

    match stop_reason {
        StopReason::Proxy(result) => result.context("proxy runtime task failed")??,
        StopReason::Accept(result) => result.context("worker accept task failed")??,
        StopReason::Signal(signal) => tracing::info!(signal, "shutdown requested"),
        StopReason::WorkerExited(lane, status) => {
            bail!("worker for lane {lane} exited unexpectedly with status {status}")
        }
        StopReason::WorkerConnectionEnded(message) => {
            bail!("worker control connection ended unexpectedly: {message}")
        }
        StopReason::WorkerMonitorFailed(error) => {
            return Err(error).context("monitor worker process status");
        }
    }
    if cleanup_failed {
        bail!("supervisor cleanup failed; see the preceding errors");
    }
    Ok(())
}

fn remove_owned_readiness_marker(path: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_file() => return Ok(()),
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    if std::fs::read_to_string(path)?.trim() == std::process::id().to_string() {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

fn effective_bot_id(account: &AccountConfig) -> &str {
    if account.bot_id.trim().is_empty() {
        &account.account_name
    } else {
        &account.bot_id
    }
}

fn default_config_path(paths: &AppPaths, workspace: Option<&Path>) -> PathBuf {
    workspace
        .and_then(Path::parent)
        .map(|parent| parent.join("config.toml"))
        .filter(|candidate| candidate.is_file())
        .unwrap_or_else(|| paths.config.clone())
}

fn local_worker_endpoint(bound: std::net::SocketAddr) -> std::net::SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    match bound.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => (Ipv4Addr::LOCALHOST, bound.port()).into(),
        IpAddr::V6(ip) if ip.is_unspecified() => (Ipv6Addr::LOCALHOST, bound.port()).into(),
        _ => bound,
    }
}

// A pending stdin read cannot be cancelled. Keep it off the Tokio blocking
// pool so runtime shutdown never needs another keypress.
fn terminal_lines(
    input: impl io::Read + Send + 'static,
) -> io::Result<mpsc::Receiver<io::Result<String>>> {
    let (tx, rx) = mpsc::channel(1);
    std::thread::Builder::new()
        .name("terminal-input".into())
        .spawn(move || {
            for line in io::BufRead::lines(io::BufReader::new(input)) {
                let failed = line.is_err();
                if tx.blocking_send(line).is_err() || failed {
                    break;
                }
            }
        })?;
    Ok(rx)
}

async fn run_terminal_commands(routes: HashMap<String, Vec<TerminalRoute>>) -> Result<()> {
    let mut lines = terminal_lines(io::stdin())?;
    println!("Terminal bot commands ready. Type .bot help for commands.");

    loop {
        print!("wow-bot> ");
        io::stdout().flush()?;
        let Some(line) = lines.recv().await.transpose()? else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }

        let input = match bot::parse_terminal_input(&line) {
            Ok(Some(input)) => input,
            Ok(None) => {
                println!("Unknown terminal command. Type .bot help for commands.");
                continue;
            }
            Err(error) => {
                println!("{error}");
                continue;
            }
        };

        match input {
            TerminalBotInput::Help => {
                println!("Terminal syntax: .bot <verb> <character> [arguments]");
                for line in bot::TERMINAL_BOT_HELP_LINES {
                    println!("{line}");
                }
                println!("Example: .bot on Twarlock");
            }
            TerminalBotInput::Command { character, text } => {
                let key = character.to_ascii_lowercase();
                let Some(matches) = routes.get(&key) else {
                    println!("No enabled bot character named {character:?} is configured.");
                    continue;
                };
                if matches.len() != 1 {
                    let lanes = matches
                        .iter()
                        .map(|route| route.lane.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    println!("Character name {character:?} is ambiguous across lanes {lanes}.");
                    continue;
                }
                let route = &matches[0];
                let (reply, response) = oneshot::channel();
                if route
                    .sender
                    .send(TerminalBotCommand {
                        text,
                        reply,
                        attended_only: false,
                    })
                    .await
                    .is_err()
                {
                    println!("Bot command route for {} is unavailable.", route.character);
                    continue;
                }
                match response.await {
                    Ok(Ok(lines)) => {
                        for line in lines {
                            println!("{line}");
                        }
                    }
                    Ok(Err(error)) => println!("{error}"),
                    Err(error) => println!("Bot command result was lost: {error}"),
                }
            }
        }
    }
    Ok(())
}

fn prepare_runtime_asset_manifest(config: &AppConfig, app_paths: &AppPaths) -> Result<()> {
    let resolved = config.runtime.runtime_data.resolved();
    let output = app_paths.generated.join("runtime-assets.json");
    let manifest =
        wow_infra::world_knowledge::generate::generate_runtime_asset_manifest(&resolved, &output)
            .with_context(|| {
            format!(
                "build runtime asset manifest from {}",
                config.runtime.runtime_data.root.display()
            )
        })?;
    tracing::info!(
        path=%output.display(),
        dbc_files=manifest.sources.dbc.files,
        map_files=manifest.sources.maps.files,
        vmap_files=manifest.sources.vmaps.files,
        mmap_files=manifest.sources.mmaps.files,
        map_ids=manifest.map_ids.len(),
        "prepared read-only AzerothCore runtime asset manifest"
    );
    Ok(())
}

/// Return whether the user corrected an invalid configured path interactively.
fn ensure_runtime_data(
    config: &mut AppConfig,
    config_path: &Path,
    explicit_root: Option<&Path>,
) -> Result<bool> {
    if let Some(root) = explicit_root {
        let root = detect_runtime_data_root(root, None).with_context(|| {
            format!(
                "--data-root does not contain valid AzerothCore runtime data: {}",
                root.display()
            )
        })?;
        config.runtime.runtime_data.root = root;
        config.runtime.runtime_data.dbc = None;
        config.runtime.runtime_data.maps = None;
        config.runtime.runtime_data.vmaps = None;
        config.runtime.runtime_data.mmaps = None;
        persist_runtime_data_paths(config, config_path)?;
        return Ok(false);
    }
    let Err(error) = wow_infra::config::validation::validate_runtime_data(&config.runtime) else {
        return Ok(false);
    };
    tracing::warn!(%error, "AzerothCore runtime data is missing or invalid");
    if !io::stdin().is_terminal() {
        bail!(
            "AzerothCore runtime data is missing or invalid: {error}. Standard input is not interactive. Fix the configured path or pass --data-root <path> to the directory containing dbc/, maps/, vmaps/, and mmaps/"
        );
    }
    let corrected = repair_runtime_paths(&config.runtime.runtime_data, prompt_runtime_path)?;
    let root_changed = corrected.root != config.runtime.runtime_data.root;
    config.runtime.runtime_data = corrected;
    if root_changed {
        // This is the existing bot-owned snapshot write for an accepted root;
        // never rewrite TOML, and do not add writes for an override-only fix.
        persist_runtime_data_paths(config, config_path)?;
    }
    Ok(true)
}

fn prompt_runtime_path(problem: RuntimePathProblem) -> Result<PathBuf> {
    let (path, reason, label, picker_title) = match problem {
        RuntimePathProblem::Root { path, reason } => (
            path,
            reason,
            "AzerothCore data directory".to_owned(),
            "Select AzerothCore data directory (contains dbc, maps, vmaps, and mmaps)".to_owned(),
        ),
        RuntimePathProblem::Directory { kind, path, reason } => (
            path,
            reason,
            format!("AzerothCore {kind} directory"),
            format!("Select the AzerothCore {kind} directory"),
        ),
    };
    println!("\nInvalid {label} {path:?}: {reason}");
    println!("Paste/type the path, or press Enter to open the native folder browser.");
    let value = prompt_line(&format!("{label} [Enter = Browse]: "))?;
    if !value.trim().is_empty() {
        return Ok(PathBuf::from(value.trim()));
    }
    let start_dir = picker_start_directory(&path);
    let fallback = match pick_runtime_data_folder(start_dir.as_deref(), &picker_title) {
        Ok(Some(path)) => return Ok(path),
        Ok(None) => "Folder selection was cancelled.",
        Err(error) => {
            tracing::warn!(%error, "native folder browser is unavailable");
            "Folder browser is unavailable."
        }
    };
    println!("{fallback} Enter the path instead.");
    Ok(PathBuf::from(prompt_required(&label)?))
}

#[cfg(target_os = "macos")]
fn pick_runtime_data_folder(start_dir: Option<&Path>, prompt: &str) -> Result<Option<PathBuf>> {
    use std::process::Command as StdCommand;

    let mut choose_folder = format!("set chosenFolder to choose folder with prompt \"{prompt}\"");
    if let Some(dir) = start_dir {
        let escaped = dir
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('\"', "\\\"");
        choose_folder.push_str(&format!(" default location POSIX file \"{escaped}\""));
    }
    let script = format!("{choose_folder}\nPOSIX path of chosenFolder");

    let output = StdCommand::new("osascript")
        .arg("-e")
        .arg(script)
        .output()
        .context("open macOS folder chooser with osascript")?;

    if output.status.success() {
        let value = String::from_utf8(output.stdout)
            .context("macOS folder chooser returned invalid UTF-8")?;
        let value = value.trim();
        if value.is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(value)))
        }
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // AppleScript uses -128 when the user presses Cancel. Treat that as normal cancellation.
        if stderr.contains("-128") || stderr.to_ascii_lowercase().contains("user canceled") {
            Ok(None)
        } else {
            bail!("macOS folder chooser failed: {}", stderr.trim())
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn pick_runtime_data_folder(start_dir: Option<&Path>, prompt: &str) -> Result<Option<PathBuf>> {
    let mut dialog = FileDialog::new().set_title(prompt);
    if let Some(start_dir) = start_dir {
        dialog = dialog.set_directory(start_dir);
    }
    Ok(dialog.pick_folder())
}

fn persist_runtime_data_paths(config: &AppConfig, config_path: &Path) -> Result<()> {
    config.save(config_path).map_err(anyhow::Error::msg)?;
    tracing::info!(root=%config.runtime.runtime_data.root.display(), config=%config_path.display(), "saved AzerothCore runtime data path");
    Ok(())
}

fn picker_start_directory(configured: &Path) -> Option<PathBuf> {
    if configured.is_dir() {
        return Some(configured.to_path_buf());
    }
    configured
        .parent()
        .filter(|parent| parent.is_dir())
        .map(Path::to_path_buf)
}

fn ensure_interactive_setup(
    config: &mut AppConfig,
    config_path: &Path,
    created: bool,
) -> Result<()> {
    let needs_account = config.accounts.iter().all(|account| !account.enabled);
    let needs_setup = created || !config.setup_complete || needs_account;
    if !needs_setup {
        return Ok(());
    }

    if !io::stdin().is_terminal() {
        if needs_account {
            bail!(
                "no enabled bot account is configured and standard input is not interactive; run the supervisor in a terminal once to complete setup, or provide a prepared --config file"
            );
        }
        return Ok(());
    }

    println!("\n=== wow-bot first-run setup ===");
    println!(
        "AzerothCore runtime data is treated as read-only. wow-bot writes only to <repo>/wow-bot-data (or WOW_BOT_HOME when explicitly set).\n"
    );

    if created || !config.setup_complete {
        configure_network_topology(config)?;
    }
    if needs_account {
        configure_first_account(config)?;
    }

    config.setup_complete = true;
    config.save(config_path).map_err(anyhow::Error::msg)?;
    println!("\nSetup saved to {}\n", config_path.display());
    Ok(())
}

fn configure_network_topology(config: &mut AppConfig) -> Result<()> {
    let local_server = prompt_yes_no("Is AzerothCore running on this same computer?", true)?;
    if local_server {
        config.upstream.auth_host = DEFAULT_LOOPBACK_HOST.into();
        config.upstream.world_host = DEFAULT_LOOPBACK_HOST.into();
    } else {
        let host = prompt_required("AzerothCore hostname or IP address")?;
        config.upstream.auth_host = host.clone();
        config.upstream.world_host = host;
    }

    let remote_clients = prompt_yes_no(
        "Will WoW clients on other computers connect to this bot server?",
        false,
    )?;
    if remote_clients {
        let detected = detect_reachable_local_ip();
        if let Some(address) = detected.as_deref() {
            println!("Detected LAN address: {address}.");
        } else {
            tracing::warn!(
                "could not automatically determine a reachable LAN address for this machine"
            );
        }
        println!(
            "For clients outside your LAN, enter your public IP address or DNS name. Set router port forwarding to this computer for TCP ports {DEFAULT_PROXY_AUTH_PORT}, {DEFAULT_PROXY_WORLD_PORT}, and {DEFAULT_TRANSPARENT_WORLD_PORT}."
        );
        let advertised = prompt_client_reachable_host(detected.as_deref())?;
        config.proxy.set_listener_bind_host(DEFAULT_PROXY_BIND_HOST);
        config.proxy.advertise_host = advertised;
    } else {
        config.proxy.set_listener_bind_host(DEFAULT_LOOPBACK_HOST);
        config.proxy.advertise_host = DEFAULT_LOOPBACK_HOST.into();
    }
    Ok(())
}

fn prompt_client_reachable_host(detected: Option<&str>) -> Result<String> {
    loop {
        let prompt = match detected {
            Some(address) => format!(
                "Address WoW clients will use (Enter for detected LAN address {address}; type a public IP/domain for Internet clients): "
            ),
            None => "Address WoW clients can reach (LAN/public IP or DNS name): ".to_owned(),
        };
        let value = prompt_line(&prompt)?;
        let value = value.trim();
        let value = if value.is_empty() {
            detected.unwrap_or_default()
        } else {
            value
        };
        if valid_client_reachable_host(value) {
            return Ok(value.to_owned());
        }
        println!("Enter an IP address or DNS name without a port, URL scheme, or path.");
    }
}

fn valid_client_reachable_host(host: &str) -> bool {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    !host.is_empty()
        && !host.contains("..")
        && host.split('.').all(|label| {
            !label.is_empty()
                && label
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

fn detect_reachable_local_ip() -> Option<String> {
    match local_ip().ok()? {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => {
            Some(ip.to_string())
        }
        _ => None,
    }
}

fn upstream_endpoint(host: &str, port: u16) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn configure_first_account(config: &mut AppConfig) -> Result<()> {
    println!("\nAdd the first bot account. Internal lane/account IDs are assigned automatically.");
    let account_name = prompt_required("WoW account name")?.to_uppercase();
    let password = loop {
        let value = rpassword::prompt_password("WoW account password: ")?;
        if !value.is_empty() {
            break value;
        }
        println!("Password cannot be empty.");
    };
    let character = prompt_optional("Character name (optional)")?;

    let next_lane = config
        .accounts
        .iter()
        .map(|a| a.lane.get())
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .context("no lane IDs remain")?;
    let next_account = config
        .accounts
        .iter()
        .map(|a| a.account.get())
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .context("no account IDs remain")?;
    config.accounts.push(AccountConfig {
        lane: LaneId::new(next_lane),
        account: AccountId::new(next_account),
        account_name,
        bot_id: String::new(),
        password,
        character,
        enabled: true,
    });
    Ok(())
}

fn prompt_required(label: &str) -> Result<String> {
    loop {
        let value = prompt_line(&format!("{label}: "))?;
        let value = value.trim();
        if !value.is_empty() {
            return Ok(value.to_owned());
        }
        println!("A value is required.");
    }
}

fn prompt_optional(label: &str) -> Result<String> {
    Ok(prompt_line(&format!("{label}: "))?.trim().to_owned())
}

fn prompt_yes_no(label: &str, default: bool) -> Result<bool> {
    let suffix = if default { " [Y/n]: " } else { " [y/N]: " };
    loop {
        let value = prompt_line(&format!("{label}{suffix}"))?;
        let value = value.trim().to_ascii_lowercase();
        if value.is_empty() {
            return Ok(default);
        }
        match value.as_str() {
            "y" | "yes" => return Ok(true),
            "n" | "no" => return Ok(false),
            _ => println!("Please answer yes or no."),
        }
    }
}

fn prompt_line(prompt: &str) -> Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    read_setup_line(&mut io::stdin().lock())
}

fn read_setup_line(input: &mut impl io::BufRead) -> Result<String> {
    let mut value = String::new();
    if input.read_line(&mut value)? == 0 {
        bail!("first-run setup was cancelled because standard input closed");
    }
    Ok(value)
}

async fn accept_workers(
    listener: TcpListener,
    routes: Arc<HashMap<LaneId, Arc<LaneIo>>>,
    disconnect_tx: mpsc::UnboundedSender<WorkerDisconnect>,
    shutting_down: Arc<AtomicBool>,
    shutdown_rx: watch::Receiver<bool>,
    mut stop: oneshot::Receiver<()>,
) -> Result<()> {
    let mut sessions = JoinSet::new();
    let result = loop {
        let (stream, peer) = tokio::select! {
            _ = &mut stop => break Ok(()),
            finished = sessions.join_next(), if !sessions.is_empty() => {
                if let Some(Err(error)) = finished {
                    tracing::warn!(%error, "worker control task failed");
                }
                continue;
            }
            accepted = listener.accept() => match accepted {
                Ok(connection) => connection,
                Err(error) => break Err(error.into()),
            },
        };
        let routes = routes.clone();
        let disconnect_tx = disconnect_tx.clone();
        let shutting_down = shutting_down.clone();
        let shutdown_rx = shutdown_rx.clone();
        sessions.spawn(async move {
            if let Err(e) = attach_worker(stream, routes, disconnect_tx, shutdown_rx).await
                && should_log_worker_disconnect(shutting_down.load(Ordering::Acquire), &e)
            {
                tracing::warn!(%peer, error=%format_args!("{e:#}"), "worker control connection ended");
            }
        });
    };
    // On requested shutdown, let healthy writers flush the independent
    // shutdown latch concurrently. A stalled writer cannot extend teardown
    // beyond the bounded grace interval or hold up another lane.
    drop(listener);
    if result.is_ok() {
        let drain = async { while sessions.join_next().await.is_some() {} };
        if tokio::time::timeout(Duration::from_secs(1), drain)
            .await
            .is_err()
        {
            tracing::warn!("some worker connections did not flush shutdown within one second");
        }
    }
    sessions.shutdown().await;
    result
}

fn should_log_worker_disconnect(shutting_down: bool, error: &anyhow::Error) -> bool {
    !shutting_down && !is_worker_eof(error)
}

fn is_worker_eof(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|error| error.kind() == io::ErrorKind::UnexpectedEof)
    })
}

async fn attach_worker(
    stream: TcpStream,
    routes: Arc<HashMap<LaneId, Arc<LaneIo>>>,
    disconnect_tx: mpsc::UnboundedSender<WorkerDisconnect>,
    shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    stream.set_nodelay(true)?;
    let (reader, writer) = stream.into_split();
    supervise_connection(reader, writer, routes, disconnect_tx, shutdown_rx).await
}

async fn supervise_connection(
    mut reader: impl tokio::io::AsyncRead + Unpin,
    mut writer: impl tokio::io::AsyncWrite + Unpin,
    routes: Arc<HashMap<LaneId, Arc<LaneIo>>>,
    disconnect_tx: mpsc::UnboundedSender<WorkerDisconnect>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<()> {
    let hello: WorkerWire = read_frame(&mut reader).await?;
    let (lane, generation) = match hello {
        WorkerWire::Hello {
            lane,
            generation,
            protocol,
        } => {
            anyhow::ensure!(
                protocol == wow_control_proto::WORKER_PROTOCOL_VERSION,
                "worker protocol {protocol} does not match supervisor protocol {}; rebuild both binaries",
                wow_control_proto::WORKER_PROTOCOL_VERSION
            );
            (lane, generation)
        }
        _ => bail!("first worker frame was not Hello"),
    };
    let route = routes
        .get(&lane)
        .with_context(|| format!("worker connected for unknown lane {lane}"))?
        .clone();
    if route.generation != generation {
        bail!(
            "stale worker generation {} for lane {}",
            generation.get(),
            lane
        );
    }
    let mut p2w = route
        .proxy_to_worker
        .lock()
        .await
        .take()
        .context("lane already has a worker connection")?;
    let mut commands = route
        .commands
        .lock()
        .await
        .take()
        .context("lane command receiver already attached")?;
    let w2p = route.worker_to_proxy.clone();
    tracing::info!(%lane, generation=generation.get(), "worker attached");

    // Keep both directions alive across frames. If either ends, drop the
    // other direction and report the attached worker exactly once.
    let outbound = async {
        loop {
            let frame = tokio::select! {
                biased;
                signal = async { shutdown_rx.wait_for(|shutdown| *shutdown).await.map(drop) } => {
                    signal.context("supervisor shutdown signal closed")?;
                    SupervisorWire::Command(SupervisorCommand::Shutdown)
                }
                normal = async {
                    tokio::select! {
                        value = p2w.recv() => value.map(SupervisorWire::Proxy).context("proxy output route closed"),
                        value = commands.recv() => value.map(SupervisorWire::Command).context("worker command route closed"),
                    }
                } => normal?,
            };
            if let SupervisorWire::Proxy(
                message @ (ProxyToWorker::SessionState { .. } | ProxyToWorker::OwnershipChanged(_)),
            ) = &frame
            {
                route.connection.lock().unwrap().observe(message);
            }
            write_frame(&mut writer, &frame).await?;
            if matches!(frame, SupervisorWire::Command(SupervisorCommand::Shutdown)) {
                return Ok(());
            }
        }
    };
    let inbound = async {
        loop {
            match read_frame::<_, WorkerWire>(&mut reader).await? {
                WorkerWire::Proxy(message) => w2p
                    .send(message)
                    .await
                    .map_err(|_| anyhow::anyhow!("proxy route closed"))?,
                WorkerWire::Event(event) => {
                    route.record_worker_event(&event, lane, std::time::Instant::now());
                    log_worker_event(event);
                }
                WorkerWire::DebugReceipt(update) => route.receipts.update(lane, generation, update),
                WorkerWire::Hello { .. } => bail!("worker sent duplicate Hello"),
            }
        }
    };
    let result: Result<()> = tokio::select! {
        result = outbound => result,
        result = inbound => result,
    };
    result.map_err(|error| {
        let message = worker_disconnect_message(lane, generation, &error.to_string());
        let _ = disconnect_tx.send(WorkerDisconnect {
            lane,
            generation,
            message: message.clone(),
        });
        error.context(message)
    })
}

fn log_worker_event(event: WorkerEvent) {
    match event {
        WorkerEvent::Ready { lane, generation } => {
            tracing::info!(%lane, generation=generation.get(), "worker ready")
        }
        WorkerEvent::Heartbeat { lane, generation } => {
            tracing::trace!(%lane, generation=generation.get(), "worker heartbeat")
        }
        WorkerEvent::Failed {
            lane,
            generation,
            reason,
        } => tracing::error!(%lane, generation=generation.get(), %reason, "worker failed"),
        WorkerEvent::Stopped { lane, generation } => {
            tracing::info!(%lane, generation=generation.get(), "worker stopped")
        }
    }
}

struct WorkerLaunch<'a> {
    path: &'a Path,
    control: &'a str,
    dbc_dir: &'a Path,
    maps_dir: &'a Path,
    mmaps_dir: &'a Path,
    vmaps_dir: &'a Path,
    transport_routes: &'a Path,
    runtime_tuning: &'a wow_infra::config::runtime_data::RuntimeTuning,
    memory: &'a HashMap<LaneId, WorkerMemoryConfig>,
    development: &'a wow_infra::development::DevelopmentStore,
    log_dir: &'a Path,
    run_id: &'a str,
}

fn worker_command(
    launch: &WorkerLaunch<'_>,
    lane: LaneId,
    generation: WorkerGeneration,
) -> Result<Command> {
    let WorkerLaunch {
        path,
        control,
        dbc_dir,
        maps_dir,
        mmaps_dir,
        vmaps_dir,
        transport_routes,
        runtime_tuning,
        memory,
        development,
        log_dir,
        run_id,
    } = *launch;
    let mut command = Command::new(path);
    command
        .kill_on_drop(true)
        .arg("--lane")
        .arg(lane.to_string())
        .arg("--generation")
        .arg(generation.get().to_string())
        .arg("--control")
        .arg(control)
        .arg("--dbc-dir")
        .arg(dbc_dir)
        .arg("--maps-dir")
        .arg(maps_dir)
        .arg("--mmaps-dir")
        .arg(mmaps_dir)
        .arg("--vmaps-dir")
        .arg(vmaps_dir)
        .arg("--transport-routes")
        .arg(transport_routes)
        .arg("--runtime-tuning-json")
        .arg(serde_json::to_string(runtime_tuning).context("serialize worker runtime tuning")?)
        .arg("--development-config-json")
        .arg(serde_json::to_string(development).context("serialize character development store")?)
        .arg("--memory-config-json")
        .arg(
            serde_json::to_string(
                memory
                    .get(&lane)
                    .context("missing worker memory configuration")?,
            )
            .context("serialize non-secret worker memory configuration")?,
        )
        .env("WOW_BOT_RUN_ID", run_id)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .envs(DiagnosticStream::WORKER.into_iter().filter_map(|stream| {
            Some((
                stream.worker_env_key()?,
                diagnostic_path(log_dir, stream, lane),
            ))
        }));
    Ok(command)
}

fn spawn_worker(
    launch: &WorkerLaunch<'_>,
    lane: LaneId,
    generation: WorkerGeneration,
    logs: &mut JoinSet<()>,
) -> Result<Child> {
    let path = launch.path;
    tracing::info!(%lane, worker=%path.display(), "starting worker process");
    let mut child = worker_command(launch, lane, generation)?
        .spawn()
        .with_context(|| format!("start worker {}", path.display()))?;

    if let Some(stdout) = child.stdout.take() {
        logs.spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!(%lane, worker_stream="stdout", message=%line, "worker log");
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        logs.spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!(%lane, worker_stream="stderr", message=%line, "worker log");
            }
        });
    }
    Ok(child)
}

async fn retire_worker_lane(
    lane: LaneId,
    routes: &HashMap<LaneId, Arc<LaneIo>>,
    children: &mut Vec<(LaneId, Child)>,
    failed_workers: &mut JoinSet<Result<()>>,
) -> bool {
    let Some(index) = children.iter().position(|(id, _)| *id == lane) else {
        return false;
    };
    let (_, mut child) = children.swap_remove(index);
    if let Some(route) = routes.get(&lane) {
        route.retire();
        route.receipts.lost(lane, route.generation);
        // If the worker never attached, close the receiver halves held in
        // the route. A finished transport has already dropped its halves.
        route.commands.lock().await.take();
        route.proxy_to_worker.lock().await.take();
    }
    failed_workers.spawn(async move {
        terminate(&mut child)
            .await
            .with_context(|| format!("terminate retired worker lane {lane}"))
    });
    true
}

fn retired_worker_cleanup_failed(
    result: std::result::Result<Result<()>, tokio::task::JoinError>,
) -> bool {
    if let Err(error) = result
        .context("join retired worker cleanup task")
        .and_then(|result| result)
    {
        tracing::error!(error = %format_args!("{error:#}"), "failed lane worker cleanup failed");
        return true;
    }
    false
}

fn exited_worker(
    children: &mut [(LaneId, Child)],
) -> std::io::Result<Option<(LaneId, ExitStatus)>> {
    for (lane, child) in children {
        if let Some(status) = child.try_wait()? {
            return Ok(Some((*lane, status)));
        }
    }
    Ok(None)
}

fn worker_disconnect_message(lane: LaneId, generation: WorkerGeneration, reason: &str) -> String {
    format!("lane {lane} generation {}: {reason}", generation.get())
}

async fn resolve_worker_bin(explicit: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        if path.is_file() {
            return path
                .canonicalize()
                .context("resolve explicit worker binary path");
        }
        bail!("worker binary does not exist: {}", path.display());
    }

    let worker_name = if cfg!(windows) {
        "wow-bot-worker.exe"
    } else {
        "wow-bot-worker"
    };
    let current_exe = env::current_exe()?;
    let profile = current_exe
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        .filter(|name| *name == "debug" || *name == "release")
        .unwrap_or(if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        });

    // Prefer the checkout the user is currently running from. This avoids a
    // stale build-time or previously moved repository path winning discovery.
    let workspace_root = env::current_dir()
        .ok()
        .and_then(|cwd| wow_infra::config::data_dir::find_workspace_root(&cwd));
    let mut candidates = Vec::new();

    if let Some(root) = workspace_root.as_ref() {
        if let Some(target_dir) = env::var_os("CARGO_TARGET_DIR") {
            candidates.push(PathBuf::from(target_dir).join(profile).join(worker_name));
        }
        candidates.push(root.join("target").join(profile).join(worker_name));
    }

    if let Some(parent) = current_exe.parent() {
        candidates.push(parent.join(worker_name));
    }

    // In a source checkout ask Cargo to verify freshness, even if the target
    // already contains a worker from an earlier protocol.
    if let Some(root) = workspace_root.as_ref() {
        tracing::warn!(workspace=%root.display(), "checking the source checkout worker build");
        let mut command = Command::new("cargo");
        command
            .current_dir(root)
            .args([
                "build",
                "--locked",
                "--message-format=json-render-diagnostics",
                "-p",
                "wow-bot-worker",
            ])
            .stdout(Stdio::piped())
            .kill_on_drop(true);
        if let Some(target_dir) = env::var_os("CARGO_TARGET_DIR") {
            // Keep relative overrides relative to the caller's directory even
            // though Cargo itself is launched from the workspace root.
            command.env("CARGO_TARGET_DIR", env::current_dir()?.join(target_dir));
        }
        if profile == "release" {
            command.arg("--release");
        }
        let mut child = command
            .spawn()
            .context("run cargo to build wow-bot-worker")?;
        let stdout = child.stdout.take().context("read worker build output")?;
        let mut artifacts = BufReader::new(stdout).lines();
        let mut built_worker = None;
        while let Some(line) = artifacts.next_line().await? {
            if let Some(path) = worker_build_artifact(&line) {
                built_worker = Some(path);
            }
        }
        let status = child.wait().await.context("wait for worker build")?;
        if !status.success() {
            bail!(
                "automatic worker build failed with status {status}; run `cargo build -p wow-bot-worker{}` in {}",
                if profile == "release" {
                    " --release"
                } else {
                    ""
                },
                root.display()
            );
        }
        // Cargo knows the effective target directory (including configuration
        // and target triples); guessing the default can select a stale binary.
        if let Some(candidate) = built_worker.filter(|path| path.is_file()) {
            tracing::info!(worker=%candidate.display(), "built and resolved worker binary");
            return Ok(candidate);
        }
        bail!("Cargo built wow-bot-worker but did not report a usable executable");
    }

    for candidate in &candidates {
        if candidate.is_file() {
            tracing::info!(worker=%candidate.display(), "resolved worker binary");
            return Ok(candidate.clone());
        }
    }

    let searched = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    bail!(
        "wow-bot-worker was not found. Searched: {searched}. Run `cargo build -p wow-bot-worker`, install the worker beside the supervisor, or pass --worker-bin <path>"
    )
}

fn worker_build_artifact(line: &str) -> Option<PathBuf> {
    let artifact: serde_json::Value = serde_json::from_str(line).ok()?;
    if artifact["reason"] != "compiler-artifact"
        || artifact["target"]["name"] != "wow-bot-worker"
        || !artifact["target"]["kind"]
            .as_array()?
            .iter()
            .any(|kind| kind == "bin")
    {
        return None;
    }
    artifact["executable"].as_str().map(PathBuf::from)
}

fn start_workers(
    children: &mut Vec<(LaneId, Child)>,
    lanes: impl IntoIterator<Item = LaneId>,
    mut spawn: impl FnMut(LaneId) -> Result<Child>,
) -> Result<()> {
    for lane in lanes {
        match spawn(lane) {
            Ok(child) => children.push((lane, child)),
            Err(error) => {
                return Err(error).with_context(|| format!("start worker lane {lane}"));
            }
        }
    }
    Ok(())
}

async fn rollback_worker_startup(
    shutting_down: &AtomicBool,
    stop_accept: oneshot::Sender<()>,
    accept_task: tokio::task::JoinHandle<Result<()>>,
    children: &mut Vec<(LaneId, Child)>,
    worker_logs: &mut JoinSet<()>,
) {
    shutting_down.store(true, Ordering::Release);
    let _ = stop_accept.send(());
    if let Err(error) = accept_task
        .await
        .context("join worker accept task")
        .and_then(|result| result)
    {
        tracing::error!(%error, "worker accept cleanup after startup failure failed");
    }
    reap_workers(children, false).await;
    worker_logs.shutdown().await;
}

async fn reap_workers(children: &mut Vec<(LaneId, Child)>, graceful: bool) -> bool {
    // One grace period for every child. A second signal can shorten it.
    let deadline = graceful.then(|| tokio::time::Instant::now() + Duration::from_secs(5));
    let (force, force_rx) = watch::channel(!graceful);
    let mut reaping = JoinSet::new();
    for (lane, mut child) in children.drain(..) {
        let force_rx = force_rx.clone();
        reaping.spawn(async move {
            let result = finish_worker(&mut child, deadline, force_rx).await;
            (lane, child, result)
        });
    }
    let mut success = true;
    let mut force_requested = !graceful;
    if graceful && !reaping.is_empty() {
        tracing::info!(
            "Waiting up to five seconds for workers to exit. A second stop signal forces cleanup now."
        );
    }
    let escalation = shutdown_signal();
    tokio::pin!(escalation);
    while !reaping.is_empty() {
        tokio::select! {
            result = reaping.join_next() => match result {
                Some(Ok((lane, child, result))) => {
                    children.push((lane, child));
                    if let Err(error) = result {
                        tracing::error!(%lane, %error, "worker cleanup failed");
                        success = false;
                    }
                }
                Some(Err(error)) => {
                    tracing::error!(%error, "worker cleanup task failed");
                    success = false;
                }
                _ => {}
            },
            signal = &mut escalation, if !force_requested => {
                tracing::warn!(signal, "second stop signal requested explicit forced cleanup");
                force_requested = true;
                force.send_replace(true);
            }
        }
    }
    success
}

async fn cancel_task<T>(task: tokio::task::JoinHandle<T>) -> Result<T, tokio::task::JoinError> {
    task.abort();
    task.await
}

async fn finish_worker(
    child: &mut Child,
    deadline: Option<tokio::time::Instant>,
    mut force: watch::Receiver<bool>,
) -> io::Result<()> {
    let Some(deadline) = deadline else {
        return terminate(child).await;
    };
    let status = match child.try_wait()? {
        Some(status) => status,
        None => tokio::select! {
            biased;
            result = child.wait() => result?,
            request = async { force.wait_for(|requested| *requested).await.map(drop) } => {
                request.map_err(|_| io::Error::other("force cleanup control closed"))?;
                terminate(child).await?;
                return Err(io::Error::other("worker required explicitly requested forced cleanup"));
            }
            _ = tokio::time::sleep_until(deadline) => {
                tracing::warn!("worker did not exit within graceful shutdown period; forcing cleanup");
                terminate(child).await?;
                return Err(io::Error::new(io::ErrorKind::TimedOut,
                    "worker required forced cleanup after graceful shutdown deadline"));
            }
        },
    };
    if !status.success() {
        return Err(io::Error::other(format!(
            "worker failed during graceful shutdown: {status}"
        )));
    }
    Ok(())
}

async fn terminate(child: &mut Child) -> io::Result<()> {
    if child.try_wait()?.is_none() {
        // Explicit retirement or forced stop is already authorized by the
        // caller. Reap on the operating-system exit event, never on elapsed time.
        child.start_kill()?;
        tokio::time::timeout(Duration::from_secs(5), child.wait())
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "forced worker exit not confirmed within five seconds",
                )
            })??;
    }
    Ok(())
}

#[cfg(unix)]
async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};
    let mut terminate = signal(SignalKind::terminate()).expect("register SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => "SIGINT",
        _ = terminate.recv() => "SIGTERM",
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() -> &'static str {
    let _ = tokio::signal::ctrl_c().await;
    "CTRL-C"
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn supervisor_passes_both_resolved_nav_asset_directories() {
        let paths = wow_infra::config::runtime_data::RuntimeDataPaths {
            root: PathBuf::from("/fixture/data"),
            dbc: None,
            maps: Some("/fixture/terrain".into()),
            vmaps: Some("/fixture/collision".into()),
            mmaps: Some("/fixture/mesh".into()),
        }
        .resolved();
        let runtime_tuning = Default::default();
        let account = AccountConfig {
            lane: LaneId(1),
            account: AccountId(1),
            account_name: "fixture".into(),
            bot_id: "test".into(),
            password: "fixture-secret-not-serialized".into(),
            character: "Fixture".into(),
            enabled: true,
        };
        let memory = HashMap::from([(
            LaneId(1),
            WorkerMemoryConfig {
                config: wow_infra::config::app::MemoryConfig {
                    database_url_env: "FIXTURE_MEMORY_URL".into(),
                    required: true,
                },
                namespace: MemoryNamespace::configured(
                    &Default::default(),
                    &account,
                    effective_bot_id(&account),
                ),
            },
        )]);
        let launch = WorkerLaunch {
            path: Path::new("fake-worker"),
            control: "127.0.0.1:1",
            dbc_dir: &paths.dbc,
            maps_dir: &paths.maps,
            mmaps_dir: &paths.mmaps,
            vmaps_dir: &paths.vmaps,
            transport_routes: Path::new("/fixture/transports.json"),
            runtime_tuning: &runtime_tuning,
            memory: &memory,
            development: &wow_infra::development::DevelopmentStore::configured(
                PathBuf::from("/fixture/state"),
                &Default::default(),
            ),
            log_dir: Path::new("/fixture/logs"),
            run_id: "test",
        };
        let command = worker_command(&launch, LaneId(1), WorkerGeneration(2)).unwrap();
        let args = command.as_std().get_args().collect::<Vec<_>>();
        let memory_arg = args
            .windows(2)
            .find(|pair| pair[0] == "--memory-config-json")
            .unwrap()[1]
            .to_str()
            .unwrap();
        let forwarded: WorkerMemoryConfig = serde_json::from_str(memory_arg).unwrap();
        assert!(forwarded.config.required);
        assert_eq!(forwarded.config.database_url_env, "FIXTURE_MEMORY_URL");
        assert_eq!(forwarded.namespace, memory[&LaneId(1)].namespace);
        assert!(!memory_arg.contains(&account.password));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--maps-dir", "/fixture/terrain"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--mmaps-dir", "/fixture/mesh"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--vmaps-dir", "/fixture/collision"])
        );
    }

    #[test]
    fn idle_terminal_does_not_block_runtime_shutdown() {
        let (input, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        writer.write_all(b"hello\n").unwrap();
        let (done, wait) = std::sync::mpsc::channel();
        let runtime_thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                let mut lines = terminal_lines(input).unwrap();
                assert_eq!(lines.recv().await.unwrap().unwrap(), "hello");
            });
            drop(runtime);
            done.send(()).unwrap();
        });
        let result = wait.recv_timeout(Duration::from_secs(3));
        drop(writer);
        runtime_thread.join().unwrap();
        result.expect("shutdown waited for terminal input");
    }

    #[tokio::test]
    async fn terminal_reports_read_failure_and_closes() {
        let mut lines = terminal_lines(&b"bad\xff\nnext\n"[..]).unwrap();
        assert_eq!(
            lines.recv().await.unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(lines.recv().await.is_none());
    }

    #[tokio::test]
    async fn later_spawn_error_reaps_previously_started_worker_before_return() {
        let mut children = Vec::new();
        let error = start_workers(&mut children, [LaneId(1), LaneId(2)], |lane| {
            if lane == LaneId(1) {
                return Ok(Command::new("/bin/sleep")
                    .arg("30")
                    .kill_on_drop(true)
                    .spawn()?);
            }
            // A directory is not executable; this is deterministic without
            // creating a file or running a real worker.
            Ok(Command::new("/").spawn()?)
        })
        .unwrap_err();
        let (stop, stopped) = oneshot::channel();
        let guard = Arc::new(AtomicBool::new(false));
        let observed = guard.clone();
        let accept = tokio::spawn(async move {
            stopped.await?;
            assert!(observed.load(Ordering::Acquire));
            Ok(())
        });
        rollback_worker_startup(&guard, stop, accept, &mut children, &mut JoinSet::new()).await;
        assert!(error.to_string().contains("start worker lane 2"));
        assert!(error.downcast_ref::<io::Error>().is_some());
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].0, LaneId(1));
        assert!(children[0].1.try_wait().unwrap().is_some());
    }

    #[tokio::test]
    async fn cancelled_task_is_joined_before_cleanup_returns() {
        struct ReportDrop(Option<oneshot::Sender<()>>);
        impl Drop for ReportDrop {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }
        let (dropped, mut observed_drop) = oneshot::channel();
        let (started, ready) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = ReportDrop(Some(dropped));
            let _ = started.send(());
            std::future::pending::<()>().await;
        });
        ready.await.unwrap();
        assert!(cancel_task(task).await.unwrap_err().is_cancelled());
        assert_eq!(observed_drop.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn worker_cleanup_handles_running_and_reaped_children() {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        terminate(&mut child).await.unwrap();
        assert!(child.try_wait().unwrap().is_some());
        terminate(&mut child).await.unwrap();
    }

    #[tokio::test]
    async fn graceful_worker_cleanup_waits_for_normal_exit_before_force() {
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 0.1; exit 0"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (_force, force_rx) = watch::channel(false);
        finish_worker(
            &mut child,
            Some(tokio::time::Instant::now() + Duration::from_secs(5)),
            force_rx,
        )
        .await
        .unwrap();
        assert!(child.try_wait().unwrap().unwrap().success());

        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (_force, force_rx) = watch::channel(true);
        let failure = finish_worker(
            &mut child,
            Some(tokio::time::Instant::now() + Duration::from_secs(5)),
            force_rx,
        )
        .await
        .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::Other);
        assert!(!child.try_wait().unwrap().unwrap().success());

        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (_force, force_rx) = watch::channel(false);
        let failure = finish_worker(&mut child, Some(tokio::time::Instant::now()), force_rx)
            .await
            .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::TimedOut);
        assert!(!child.try_wait().unwrap().unwrap().success());
    }

    #[tokio::test]
    async fn worker_monitor_reports_the_lane_for_an_exited_child() {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg("exit 7")
            .spawn()
            .expect("start test worker");
        child.wait().await.expect("wait for test worker");
        let mut children = vec![(LaneId(4), child)];

        let exited = exited_worker(&mut children).expect("check worker status");

        assert_eq!(
            exited.map(|(lane, status)| (lane, status.code())),
            Some((LaneId(4), Some(7)))
        );
    }

    #[tokio::test]
    async fn retiring_one_worker_leaves_the_other_lane_available() {
        fn lane() -> Arc<LaneIo> {
            let (_, proxy_to_worker) = mpsc::channel(1);
            let (worker_to_proxy, _) = mpsc::channel(1);
            let (command_tx, commands) = mpsc::channel(1);
            Arc::new(LaneIo {
                receipts: Default::default(),
                worker_to_proxy,
                proxy_to_worker: Mutex::new(Some(proxy_to_worker)),
                commands: Mutex::new(Some(commands)),
                command_tx,
                connection: Default::default(),
                last_heartbeat: std::sync::Mutex::new(Some(std::time::Instant::now())),
                worker_lifecycle: watch::channel(WorkerLifecycle::Ready(WorkerGeneration(1))).0,
                generation: WorkerGeneration(1),
            })
        }
        let spawn = || {
            Command::new("/bin/sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .unwrap()
        };
        let a = LaneId(1);
        let b = LaneId(2);
        let routes = HashMap::from([(a, lane()), (b, lane())]);
        let mut children = vec![(a, spawn()), (b, spawn())];
        let mut failed = JoinSet::new();

        assert!(retire_worker_lane(a, &routes, &mut children, &mut failed).await);
        assert!(!retire_worker_lane(a, &routes, &mut children, &mut failed).await);
        assert_eq!(
            *routes[&a].worker_lifecycle.borrow(),
            WorkerLifecycle::Retired(WorkerGeneration(1))
        );
        assert!(
            !routes[&a]
                .worker_lifecycle
                .borrow()
                .ready_for(Some(WorkerGeneration(1)))
        );
        assert!(!routes[&a].transport_ready(std::time::Instant::now()));
        let late = std::time::Instant::now();
        // The retired exact generation can still have messages in flight.
        routes[&a].record_worker_event(
            &WorkerEvent::Ready {
                lane: a,
                generation: WorkerGeneration(1),
            },
            a,
            late,
        );
        routes[&a].record_worker_event(
            &WorkerEvent::Heartbeat {
                lane: a,
                generation: WorkerGeneration(1),
            },
            a,
            late,
        );
        assert!(
            !routes[&a]
                .worker_lifecycle
                .borrow()
                .ready_for(Some(WorkerGeneration(1))),
            "retirement is terminal"
        );
        assert!(routes[&a].last_heartbeat.lock().unwrap().is_none());
        assert!(!routes[&a].transport_ready(std::time::Instant::now()));
        assert!(routes[&b].transport_ready(std::time::Instant::now()));
        assert!(routes[&a].command_tx.is_closed());
        assert!(
            routes[&b]
                .worker_lifecycle
                .borrow()
                .ready_for(Some(WorkerGeneration(1)))
        );
        assert!(!routes[&b].command_tx.is_closed());
        assert_eq!(children[0].0, b);
        assert!(children[0].1.try_wait().unwrap().is_none());

        assert!(!retired_worker_cleanup_failed(
            failed.join_next().await.unwrap()
        ));
        terminate(&mut children[0].1).await.unwrap();
    }

    #[tokio::test]
    async fn retired_worker_cleanup_failure_survives_later_successful_shutdown_drain() {
        let mut failed_workers = JoinSet::new();
        let mut cleanup_failed = false;
        assert!(
            !failed_workers
                .join_next()
                .await
                .is_some_and(retired_worker_cleanup_failed)
        );
        failed_workers.spawn(async { Err(anyhow::anyhow!("synthetic cleanup failure")) });
        cleanup_failed |= failed_workers
            .join_next()
            .await
            .is_some_and(retired_worker_cleanup_failed);
        assert!(cleanup_failed);
        failed_workers.spawn(async { Ok(()) });
        while let Some(result) = failed_workers.join_next().await {
            cleanup_failed |= retired_worker_cleanup_failed(result);
        }
        assert!(cleanup_failed);
    }

    #[tokio::test]
    async fn retired_worker_shutdown_drain_reports_cleanup_and_join_failures() {
        for cancel in [false, true] {
            let mut failed_workers = JoinSet::new();
            if cancel {
                failed_workers
                    .spawn(std::future::pending::<Result<()>>())
                    .abort();
            } else {
                failed_workers.spawn(async { Err(anyhow::anyhow!("synthetic cleanup failure")) });
            }
            failed_workers.spawn(async { Ok(()) });
            let mut cleanup_failed = false;
            while let Some(result) = failed_workers.join_next().await {
                cleanup_failed |= retired_worker_cleanup_failed(result);
            }
            assert!(cleanup_failed);
        }
        let mut failed_workers = JoinSet::new();
        failed_workers.spawn(async { Ok(()) });
        let mut cleanup_failed = false;
        while let Some(result) = failed_workers.join_next().await {
            cleanup_failed |= retired_worker_cleanup_failed(result);
        }
        assert!(!cleanup_failed);
    }

    #[tokio::test]
    async fn latched_shutdown_bypasses_a_full_command_queue() {
        let lane = LaneId(4);
        let generation = WorkerGeneration(2);
        let (worker, connection) = tokio::io::duplex(1024);
        let (reader, writer) = tokio::io::split(connection);
        let (mut worker_read, mut worker_write) = tokio::io::split(worker);
        let (_proxy_tx, proxy_rx) = mpsc::channel(1);
        let (worker_tx, _worker_rx) = mpsc::channel(1);
        let (command_tx, commands) = mpsc::channel(1);
        command_tx
            .try_send(SupervisorCommand::StartLane(lane))
            .unwrap();
        let route = Arc::new(LaneIo {
            receipts: Default::default(),
            worker_lifecycle: watch::channel(WorkerLifecycle::Starting(generation)).0,
            worker_to_proxy: worker_tx,
            proxy_to_worker: Mutex::new(Some(proxy_rx)),
            commands: Mutex::new(Some(commands)),
            command_tx,
            connection: Default::default(),
            last_heartbeat: Default::default(),
            generation,
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        shutdown_tx.send_replace(true);
        write_frame(
            &mut worker_write,
            &WorkerWire::Hello {
                lane,
                generation,
                protocol: wow_control_proto::WORKER_PROTOCOL_VERSION,
            },
        )
        .await
        .unwrap();
        let (disconnect_tx, mut disconnect_rx) = mpsc::unbounded_channel();
        let process = supervise_connection(
            reader,
            writer,
            Arc::new(HashMap::from([(lane, route)])),
            disconnect_tx,
            shutdown_rx,
        );
        let (result, frame) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(process, read_frame::<_, SupervisorWire>(&mut worker_read))
        })
        .await
        .unwrap();
        result.unwrap();
        assert!(matches!(
            frame.unwrap(),
            SupervisorWire::Command(SupervisorCommand::Shutdown)
        ));
        assert!(
            disconnect_rx.try_recv().is_err(),
            "graceful flush is not a failure"
        );
    }

    #[tokio::test]
    async fn supervisor_rejects_unversioned_worker_before_installing_lane() {
        let (mut worker, reader) = tokio::io::duplex(256);
        let (writer, _worker_read) = tokio::io::duplex(256);
        write_frame(
            &mut worker,
            &WorkerWire::Hello {
                lane: LaneId(4),
                generation: WorkerGeneration(2),
                protocol: 0,
            },
        )
        .await
        .unwrap();
        let (disconnect, mut disconnections) = mpsc::unbounded_channel();
        let (_shutdown, shutdown_rx) = watch::channel(false);
        let result = supervise_connection(
            reader,
            writer,
            Arc::new(HashMap::new()),
            disconnect,
            shutdown_rx,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(result.contains("does not match supervisor protocol"));
        assert!(
            disconnections.try_recv().is_err(),
            "no attached lane was disconnected"
        );
    }

    async fn check_worker_failure(duplicate_hello: bool) {
        let lane = LaneId(4);
        let generation = WorkerGeneration(2);
        let (mut worker, reader) = tokio::io::duplex(1024);
        let (writer, output) = tokio::io::duplex(1024);
        let (proxy_tx, proxy_rx) = mpsc::channel(1);
        let (worker_tx, _worker_rx) = mpsc::channel(1);
        let (command_tx, commands) = mpsc::channel(1);
        let route = Arc::new(LaneIo {
            receipts: Default::default(),
            worker_lifecycle: watch::channel(WorkerLifecycle::Starting(generation)).0,
            worker_to_proxy: worker_tx,
            proxy_to_worker: Mutex::new(Some(proxy_rx)),
            commands: Mutex::new(Some(commands)),
            command_tx,
            connection: Default::default(),
            last_heartbeat: Default::default(),
            generation,
        });
        let hello = WorkerWire::Hello {
            lane,
            generation,
            protocol: wow_control_proto::WORKER_PROTOCOL_VERSION,
        };
        write_frame(&mut worker, &hello).await.unwrap();
        if duplicate_hello {
            write_frame(&mut worker, &hello).await.unwrap();
        } else {
            // Keep the input open so only the output can fail.
            drop(output);
            route
                .command_tx
                .send(SupervisorCommand::Shutdown)
                .await
                .unwrap();
        }
        let routes = Arc::new(HashMap::from([(lane, route)]));
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_shutdown, shutdown_rx) = watch::channel(false);
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            supervise_connection(reader, writer, routes, tx, shutdown_rx),
        )
        .await
        .expect("control loop stalled")
        .unwrap_err();
        let report = rx.try_recv().unwrap();
        assert_eq!(report.message, error.to_string());
        assert_eq!(report.lane, LaneId(4));
        assert_eq!(report.generation, WorkerGeneration(2));
        assert!(report.message.starts_with("lane 4 generation 2:"));
        if duplicate_hello {
            assert!(report.message.contains("duplicate Hello"));
        } else {
            assert!(error.chain().any(|e| {
                e.downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
            }));
        }
        assert!(rx.try_recv().is_err());
        assert!(proxy_tx.is_closed());
    }

    #[tokio::test]
    async fn duplicate_hello_stops_writer_and_reports_disconnect() {
        check_worker_failure(true).await;
    }

    #[tokio::test]
    async fn broken_writer_reports_disconnect_while_reader_is_idle() {
        check_worker_failure(false).await;
    }

    #[test]
    fn worker_uses_the_bound_port_and_localhost_for_wildcard_listeners() {
        assert_eq!(
            local_worker_endpoint("0.0.0.0:54545".parse().unwrap()).to_string(),
            "127.0.0.1:54545"
        );
        assert_eq!(
            local_worker_endpoint("[::]:56565".parse().unwrap()).to_string(),
            "[::1]:56565"
        );
        assert_eq!(
            local_worker_endpoint("192.0.2.1:7878".parse().unwrap()).to_string(),
            "192.0.2.1:7878"
        );
    }

    #[test]
    fn upstream_ipv6_endpoint_uses_socket_address_brackets() {
        assert_eq!(upstream_endpoint("::1", 1234), "[::1]:1234");
        assert_eq!(upstream_endpoint("[::1]", 1234), "[::1]:1234");
        assert_eq!(upstream_endpoint("example.test", 1234), "example.test:1234");
    }

    #[test]
    fn setup_eof_is_not_a_blank_answer() {
        assert_eq!(read_setup_line(&mut &b"\n"[..]).unwrap(), "\n");
        assert!(
            read_setup_line(&mut &b""[..])
                .unwrap_err()
                .to_string()
                .contains("cancelled")
        );
    }

    #[test]
    fn data_home_override_cannot_select_an_unrelated_toml() {
        let root = env::temp_dir().join(format!("wow-app-config-test-{}", std::process::id()));
        let workspace = root.join("real").join("wow-bot");
        let data_home = root.join("unrelated").join("some-dir").join("custom-home");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&data_home).unwrap();
        let wanted = workspace.parent().unwrap().join("config.toml");
        let wrong = data_home
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("config.toml");
        std::fs::write(&wanted, "").unwrap();
        std::fs::write(&wrong, "").unwrap();
        let paths = AppPaths::from_root(data_home);
        assert_eq!(default_config_path(&paths, Some(&workspace)), wanted);
        assert_eq!(default_config_path(&paths, None), paths.config);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn automatic_worker_build_uses_cargos_actual_binary_path() {
        let line = serde_json::json!({
            "reason": "compiler-artifact",
            "target": {"name": "wow-bot-worker", "kind": ["bin"]},
            "executable": "/custom/aarch64-apple-darwin/release/wow-bot-worker"
        });
        assert_eq!(
            worker_build_artifact(&line.to_string()),
            Some(PathBuf::from(
                "/custom/aarch64-apple-darwin/release/wow-bot-worker"
            ))
        );
        let mut library = line;
        library["target"]["kind"] = serde_json::json!(["lib"]);
        assert!(worker_build_artifact(&library.to_string()).is_none());
        assert!(worker_build_artifact("not an artifact").is_none());
    }

    #[test]
    fn worker_disconnect_message_identifies_lane_and_generation() {
        assert_eq!(
            worker_disconnect_message(LaneId(4), WorkerGeneration(2), "unexpected end of file"),
            "lane 4 generation 2: unexpected end of file"
        );
    }

    #[test]
    fn worker_disconnect_is_not_logged_as_a_warning_during_shutdown() {
        let other_error = anyhow::anyhow!("connection reset");
        assert!(!should_log_worker_disconnect(true, &other_error));
        assert!(should_log_worker_disconnect(false, &other_error));
    }

    #[test]
    fn worker_eof_is_not_logged_as_a_warning() {
        let error = anyhow::Error::new(io::Error::from(io::ErrorKind::UnexpectedEof));

        assert!(is_worker_eof(&error));
        assert!(!should_log_worker_disconnect(false, &error));
    }
}

#[cfg(test)]
mod portable_lifecycle_tests {
    use super::*;

    #[test]
    fn withdrawing_readiness_keeps_another_supervisors_marker() {
        let root =
            std::env::temp_dir().join(format!("wow-readiness-marker-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("supervisor-ready");
        std::fs::write(&path, "another-owner").unwrap();
        remove_owned_readiness_marker(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "another-owner");
        std::fs::write(&path, format!("{}\n", std::process::id())).unwrap();
        remove_owned_readiness_marker(&path).unwrap();
        assert!(!path.exists());
        std::fs::remove_dir(root).unwrap();
    }

    #[test]
    fn readiness_requires_fresh_heartbeat_on_current_open_generation() {
        let lane = LaneId(4);
        let generation = WorkerGeneration(2);
        let (_proxy, proxy_to_worker) = mpsc::channel(1);
        let (worker_to_proxy, _worker) = mpsc::channel(1);
        let (command_tx, commands) = mpsc::channel(1);
        let route = LaneIo {
            receipts: Default::default(),
            worker_lifecycle: watch::channel(WorkerLifecycle::Starting(generation)).0,
            worker_to_proxy,
            proxy_to_worker: Mutex::new(Some(proxy_to_worker)),
            commands: Mutex::new(Some(commands)),
            command_tx,
            connection: Default::default(),
            last_heartbeat: Default::default(),
            generation,
        };
        let now = std::time::Instant::now();
        route.record_worker_event(&WorkerEvent::Heartbeat { lane, generation }, lane, now);
        assert!(!route.transport_ready(now));
        route.record_worker_event(&WorkerEvent::Ready { lane, generation }, lane, now);
        assert!(route.transport_ready(now));
        let later = now + Duration::from_secs(16);
        route.record_worker_event(
            &WorkerEvent::Heartbeat {
                lane,
                generation: WorkerGeneration(1),
            },
            lane,
            later,
        );
        assert!(!route.transport_ready(later));
        assert!(route.worker_lifecycle.borrow().ready_for(Some(generation)));
        assert!(route.transport_ready(now + Duration::from_secs(15)));
        route.record_worker_event(&WorkerEvent::Heartbeat { lane, generation }, lane, later);
        assert!(route.transport_ready(later));
        route.retire();
        assert!(!route.transport_ready(later));
    }
}
