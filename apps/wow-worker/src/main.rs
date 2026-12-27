use anyhow::{Context, Result, bail};
use std::{env, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
    sync::mpsc,
};
use tracing_subscriber::EnvFilter;
use wow_control_proto::{
    ActionTransportResult, ProxyToWorker, SupervisorCommand, SupervisorWire, WorkerEvent,
    WorkerWire,
    net::{read_frame, write_frame},
};
use wow_domain::{ActivationStage, LaneId, Mission, PauseReasons, WorkerGeneration};
use wow_engine::{
    activity::ActivityArbiter,
    lane::{LaneEngine, LaneMessage, LaneState},
};
use wow_infra::logging::structured::{DiagnosticLogger, DiagnosticStream};
use wow_infra::memory::durable::{self, MemoryStartup, WorkerMemoryConfig};
use wow_state::AuthoritativeState;

#[derive(Debug)]
struct Args {
    lane: LaneId,
    generation: WorkerGeneration,
    control: String,
    maps_dir: std::path::PathBuf,
    mmaps_dir: std::path::PathBuf,
    vmaps_dir: Option<std::path::PathBuf>,
    dbc_dir: Option<std::path::PathBuf>,
    transport_routes: Option<std::path::PathBuf>,
    runtime_tuning: wow_infra::config::runtime_data::RuntimeTuning,
    memory: Option<WorkerMemoryConfig>,
    development: Option<wow_infra::development::DevelopmentStore>,
}

fn args() -> Result<Args> {
    parse_args(env::args().skip(1))
}

fn parse_args(mut it: impl Iterator<Item = String>) -> Result<Args> {
    let mut lane = None;
    let mut generation = None;
    let mut control = None;
    let mut maps_dir = None;
    let mut mmaps_dir = None;
    let mut vmaps_dir = None;
    let mut dbc_dir = None;
    let mut transport_routes = None;
    let mut runtime_tuning = None;
    let mut memory = None;
    let mut development = None;
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--lane" => {
                lane = Some(LaneId(
                    it.next().context("--lane requires a value")?.parse()?,
                ))
            }
            "--generation" => {
                generation = Some(WorkerGeneration(
                    it.next()
                        .context("--generation requires a value")?
                        .parse()?,
                ))
            }
            "--control" => control = Some(it.next().context("--control requires a value")?),
            "--maps-dir" => {
                maps_dir = Some(std::path::PathBuf::from(
                    it.next().context("--maps-dir requires a value")?,
                ))
            }
            "--mmaps-dir" => {
                mmaps_dir = Some(std::path::PathBuf::from(
                    it.next().context("--mmaps-dir requires a value")?,
                ))
            }
            "--vmaps-dir" => {
                vmaps_dir = Some(std::path::PathBuf::from(
                    it.next().context("--vmaps-dir requires a value")?,
                ))
            }
            "--dbc-dir" => {
                dbc_dir = Some(std::path::PathBuf::from(
                    it.next().context("--dbc-dir requires a value")?,
                ));
            }
            "--transport-routes" => {
                transport_routes = Some(std::path::PathBuf::from(
                    it.next().context("--transport-routes requires a value")?,
                ))
            }
            "--runtime-tuning-json" => {
                let value = it
                    .next()
                    .context("--runtime-tuning-json requires a value")?;
                runtime_tuning =
                    Some(serde_json::from_str(&value).context("parse runtime tuning")?);
            }
            "--development-config-json" => {
                development = Some(serde_json::from_str(
                    &it.next()
                        .context("--development-config-json requires a value")?,
                )?);
            }
            "--memory-config-json" => {
                let value = it.next().context("--memory-config-json requires a value")?;
                memory = Some(
                    serde_json::from_str(&value)
                        .context("parse non-secret memory configuration")?,
                );
            }
            "--help" | "-h" => {
                println!(
                    "usage: wow-bot-worker --lane <id> --generation <n> --control <host:port> --maps-dir <path> --mmaps-dir <path> [--vmaps-dir <path>]"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument {other}"),
        }
    }
    Ok(Args {
        lane: lane.context("missing --lane")?,
        generation: generation.context("missing --generation")?,
        control: control.context("missing --control")?,
        maps_dir: maps_dir.context("missing --maps-dir")?,
        mmaps_dir: mmaps_dir.context("missing --mmaps-dir")?,
        vmaps_dir,
        dbc_dir,
        transport_routes,
        runtime_tuning: runtime_tuning.unwrap_or_default(),
        memory,
        development,
    })
}

fn initial_state(args: &Args) -> LaneState {
    LaneState {
        lane: args.lane,
        worker: args.generation,
        ownership: Default::default(),
        movement_epoch: Default::default(),
        mission: Mission::idle(),
        mission_revision: Default::default(),
        permission_revision: Default::default(),
        pause: PauseReasons::STARTUP_GATE,
        activation: ActivationStage::Observe,
        authoritative: AuthoritativeState::default(),
        activity: ActivityArbiter::default(),
    }
}

// Version of the worker diagnostic event vocabulary, not the CLI report.
const DIAGNOSTIC_SCHEMA_VERSION: u32 = 2;

fn diagnostic_identity(generation: WorkerGeneration) -> serde_json::Value {
    serde_json::json!({
        "process_id": std::process::id(),
        "worker_generation": generation,
        "git_revision": option_env!("WOW_WORKER_GIT_REVISION"),
        "diagnostic_schema_version": DIAGNOSTIC_SCHEMA_VERSION,
    })
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = args()?;
    // A managed worker independently verifies the backend before Hello/Ready;
    // the supervisor's earlier success does not prove this worker is ready.
    let durable_memory = if let Some(memory) = &args.memory {
        match durable::establish(&memory.config)
            .await
            .map_err(anyhow::Error::msg)?
        {
            MemoryStartup::Ready(backend) => {
                tracing::info!("worker durable memory backend readiness verified");
                Some(backend.start_actor(memory.namespace))
            }
            MemoryStartup::Unavailable(reason) => {
                tracing::warn!(%reason, "worker optional durable memory unavailable");
                None
            }
        }
    } else {
        tracing::warn!("standalone worker has no durable memory configuration");
        None
    };
    let run_id = env::var("WOW_BOT_RUN_ID").unwrap_or_else(|_| "unknown-run".into());
    let diagnostics = DiagnosticLogger::worker_from_env(run_id, args.lane);
    for stream in DiagnosticStream::WORKER {
        diagnostics.record(
            stream,
            args.lane,
            "run_started",
            diagnostic_identity(args.generation),
        );
    }
    let terrain = wow_navigation::TerrainSampler::new(&args.maps_dir).map_err(|e| {
        anyhow::anyhow!(
            "failed to initialize terrain sampler at {}: {e:?}",
            args.maps_dir.display()
        )
    })?;
    // Keep the existing navmesh step planner. Smaller 100 ms steps preserve
    // normal ground-run speed while giving the client frequent position updates.
    let movement_controller = match &args.vmaps_dir {
        Some(vmaps) => wow_navigation::MovementController::new_with_mmaps_and_vmaps(
            terrain,
            &args.mmaps_dir,
            vmaps,
        ),
        None => wow_navigation::MovementController::new_with_mmaps(terrain, &args.mmaps_dir),
    }
    .map_err(|e| {
        anyhow::anyhow!(
            "failed to initialize Detour/MMAP navigation at {} (VMAP override: {:?}): {e:?}",
            args.mmaps_dir.display(),
            args.vmaps_dir
        )
    })?
    .with_maximum_step(0.7);
    let transport_routes = if let Some(path) =
        args.transport_routes.as_ref().filter(|path| path.is_file())
    {
        let catalog = wow_navigation::transports::TransportRouteCatalog::load(path)
            .map_err(anyhow::Error::msg)?;
        let (validated, rejected) = catalog.validate_navigation(&movement_controller);
        for reason in rejected {
            tracing::warn!(%reason, "authored transport leg failed navigation validation and is disabled");
        }
        tracing::info!(path=%path.display(), valid_legs=validated.len(), "authored transport route catalog validated");
        Some(validated)
    } else {
        tracing::info!(path=?args.transport_routes, "transport route catalog is missing; transport traversal is disabled");
        None
    };
    let stream = match TcpStream::connect(&args.control).await {
        Ok(stream) => {
            diagnostics.record(
                DiagnosticStream::Network,
                args.lane,
                "control_connected",
                serde_json::json!({"generation": args.generation.get()}),
            );
            stream
        }
        Err(error) => {
            diagnostics.record(
                DiagnosticStream::Network,
                args.lane,
                "control_connect_failed",
                serde_json::json!({"error_kind": format!("{:?}", error.kind())}),
            );
            diagnostics.flush();
            return Err(error).with_context(|| {
                format!("failed to connect worker control socket {}", args.control)
            });
        }
    };
    stream.set_nodelay(true)?;
    let (reader, mut writer) = stream.into_split();

    write_frame(
        &mut writer,
        &WorkerWire::Hello {
            lane: args.lane,
            generation: args.generation,
            protocol: wow_control_proto::WORKER_PROTOCOL_VERSION,
        },
    )
    .await?;
    write_frame(
        &mut writer,
        &WorkerWire::Event(WorkerEvent::Ready {
            lane: args.lane,
            generation: args.generation,
        }),
    )
    .await?;

    let (lane_tx, lane_rx) = mpsc::channel(256);
    let (proxy_tx, proxy_rx) = mpsc::channel(256);
    let (receipt_tx, receipt_rx) = mpsc::channel(256);
    let mut engine = LaneEngine::new(initial_state(&args), lane_rx, proxy_tx)
        .with_debug_receipts(receipt_tx)
        .with_movement_controller(movement_controller)
        .with_runtime_tuning(args.runtime_tuning.clone())
        .with_development_store(args.development.clone())
        .with_diagnostics(diagnostics.clone())
        .with_durable_memory(
            durable_memory,
            args.memory
                .as_ref()
                .is_some_and(|memory| memory.config.required),
        );
    if let Some(routes) = transport_routes {
        engine = engine.with_transport_routes(routes);
    }
    if let Some(dbc) = args.dbc_dir.as_ref() {
        engine = engine.with_travel_data_source(dbc);
    }
    let mut engine_task = tokio::spawn(engine.run());
    let lane = args.lane;
    let generation = args.generation;
    let (transport, engine_stopped) = tokio::select! {
        result = run_transport((reader, writer), proxy_rx, Some(receipt_rx), &lane_tx, lane, generation, &diagnostics) => (result, false),
        result = &mut engine_task => (result.context("worker engine task failed"), true),
    };

    diagnostics.record(
        DiagnosticStream::Network,
        lane,
        "control_connection_closed",
        serde_json::json!({"generation": generation.get()}),
    );
    let engine_result = if engine_stopped {
        Ok(())
    } else {
        // run_transport has dropped its outgoing receiver. The engine cannot
        // block waiting for a writer after the transport finishes.
        let _ = lane_tx.send(LaneMessage::Shutdown).await;
        engine_task.await.context("worker engine task failed")
    };
    diagnostics.flush();
    transport?;
    engine_result
}

async fn run_transport(
    (reader, mut writer): (impl AsyncRead + Unpin, impl AsyncWrite + Unpin),
    mut proxy_rx: mpsc::Receiver<wow_control_proto::WorkerToProxy>,
    mut receipts: Option<mpsc::Receiver<wow_control_proto::DebugReceiptUpdate>>,
    lane_tx: &mpsc::Sender<LaneMessage>,
    lane: LaneId,
    generation: WorkerGeneration,
    diagnostics: &DiagnosticLogger,
) -> Result<()> {
    let outbound = async move {
        let mut heartbeat = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    write_frame(&mut writer, &WorkerWire::Event(WorkerEvent::Heartbeat { lane, generation })).await?;
                }
                receipt = async {
                    match &mut receipts {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Some(receipt) = receipt {
                        write_frame(&mut writer, &WorkerWire::DebugReceipt(receipt)).await?;
                    } else {
                        receipts = None;
                    }
                }
                message = proxy_rx.recv() => {
                    let Some(message) = message else { break; };
                    write_frame(&mut writer, &WorkerWire::Proxy(message)).await?;
                }
            }
        }
        Result::<()>::Ok(())
    };
    tokio::select! {
        result = read_control(reader, lane_tx, lane, generation, diagnostics) => result,
        result = outbound => result.context("write worker control frame"),
    }
}

async fn read_control(
    mut reader: impl AsyncRead + Unpin,
    lane_tx: &mpsc::Sender<LaneMessage>,
    lane: LaneId,
    generation: WorkerGeneration,
    diagnostics: &DiagnosticLogger,
) -> Result<()> {
    let mut world_transfer_held = false;
    loop {
        let message = match read_frame::<_, SupervisorWire>(&mut reader).await {
            Ok(message) => message,
            Err(wow_control_proto::net::NetCodecError::Io(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(error) => return Err(error).context("read worker control frame"),
        };
        match message {
            SupervisorWire::Proxy(ProxyToWorker::Observation(observation)) => {
                if matches!(
                    &*observation,
                    wow_state::ProtocolObservation::LootOpened {
                        ownership: wow_state::LootOwnership::Bot,
                        ..
                    } | wow_state::ProtocolObservation::LootClosed {
                        ownership: wow_state::LootOwnership::Bot
                    } | wow_state::ProtocolObservation::LootInterrupted { .. }
                        | wow_state::ProtocolObservation::LootRejected { .. }
                        | wow_state::ProtocolObservation::LootReleasedWithoutWindow { .. }
                ) {
                    tracing::warn!(
                        ?lane,
                        "ignored unbound legacy Bot loot semantic observation on v13"
                    );
                    continue;
                }
                if lane_tx
                    .send(LaneMessage::Observation(*observation))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::LootPhysicalState(snapshot)) => {
                if snapshot.lane == lane
                    && snapshot.worker == generation
                    && lane_tx
                        .send(LaneMessage::LootPhysicalState(snapshot))
                        .await
                        .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::LootSemantic(event)) => {
                if event.key.lane == lane
                    && event.key.worker == generation
                    && lane_tx
                        .send(LaneMessage::LootSemantic(event))
                        .await
                        .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::TrainerAdmission(event)) => {
                if event.key.lane == lane
                    && event.key.worker == generation
                    && lane_tx
                        .send(LaneMessage::TrainerAdmission(event))
                        .await
                        .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::OwnershipChanged(owner)) => {
                world_transfer_held = owner.world_transfer_held;
                if lane_tx
                    .send(LaneMessage::Ownership {
                        generation: owner.generation,
                        movement: owner.movement_epoch,
                        bot_allowed: owner.bot_allowed,
                        world_transfer_held: owner.world_transfer_held,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::MovementFence(epoch)) => {
                if lane_tx
                    .send(LaneMessage::MovementFence(epoch))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::WorkerGeneration(current)) => {
                if current != generation {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::Shutdown) => break,
            SupervisorWire::Proxy(ProxyToWorker::ForgetReconnectMemory(request)) => {
                if lane_tx
                    .send(LaneMessage::ForgetReconnectMemory(request))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::DefaultHeadlessMission {
                character_guid,
                mission_id,
            }) => {
                if lane_tx
                    .send(LaneMessage::DefaultHeadlessMission {
                        character_guid,
                        mission_id,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::ActionResult {
                action,
                result,
                loot_admission,
            }) => {
                tracing::info!(?action, ?result, "gameplay action transport result");
                let accepted = matches!(result, ActionTransportResult::Accepted);
                diagnostics.record(
                    DiagnosticStream::Network,
                    lane,
                    "action_transport_result",
                    serde_json::json!({
                        "action_id": action.get(),
                        "accepted": accepted,
                    }),
                );
                if accepted
                    && let Some(binding) = loot_admission
                    && binding.key.action == action
                    && binding.key.lane == lane
                    && binding.key.worker == generation
                    && lane_tx
                        .send(LaneMessage::LootQueueBinding(binding))
                        .await
                        .is_err()
                {
                    break;
                }
                if lane_tx
                    .send(LaneMessage::DebugTransportResult { action, accepted })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Proxy(ProxyToWorker::SessionState {
                connected,
                in_world,
            }) => {
                tracing::info!(
                    connected,
                    in_world,
                    "configured session state received from proxy"
                );
                diagnostics.record(
                    DiagnosticStream::Network,
                    lane,
                    "session_state_received",
                    serde_json::json!({
                        "connected": connected,
                        "in_world": in_world,
                    }),
                );
                // A live socket is not proof of an entered character world. Wait for
                // SMSG_LOGIN_VERIFY_WORLD from AzerothCore before creating EnteredWorld.
                // A server-held far transfer is not logout: the preceding ownership
                // fence blocks dispatch until the server confirms the destination.
                if !connected {
                    world_transfer_held = false;
                }
                if (!connected || (!in_world && !world_transfer_held))
                    && lane_tx
                        .send(LaneMessage::Observation(
                            wow_state::ProtocolObservation::LeftWorld,
                        ))
                        .await
                        .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Command(SupervisorCommand::ReplaceMission {
                lane: target,
                mission,
            }) if target == lane => {
                if lane_tx
                    .send(LaneMessage::ReplaceMission(mission))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Command(SupervisorCommand::SetPause {
                lane: target,
                reasons,
            }) if target == lane => {
                if lane_tx.send(LaneMessage::SetPause(reasons)).await.is_err() {
                    break;
                }
            }
            SupervisorWire::Command(SupervisorCommand::UpdatePause {
                lane: target,
                set,
                clear,
            }) if target == lane => {
                if lane_tx
                    .send(LaneMessage::UpdatePause { set, clear })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Command(SupervisorCommand::DebugAction {
                lane: target,
                request,
            }) if target == lane => {
                // The worker reader handles these frames in order. Start watching
                // before the engine can send a request or its prerequisite stop.
                if lane_tx
                    .send(LaneMessage::DebugAction(request))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            SupervisorWire::Command(SupervisorCommand::StopLane(target)) if target == lane => break,
            SupervisorWire::Command(SupervisorCommand::Shutdown) => break,
            SupervisorWire::Command(SupervisorCommand::StartLane(target)) if target == lane => {
                let _ = lane_tx
                    .send(LaneMessage::UpdatePause {
                        set: PauseReasons::empty(),
                        clear: PauseReasons::STARTUP_GATE,
                    })
                    .await;
                let _ = lane_tx
                    .send(LaneMessage::SetActivation(ActivationStage::Act))
                    .await;
            }
            SupervisorWire::Command(_) => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_diagnostics_label_the_worker_build() {
        let identity = diagnostic_identity(WorkerGeneration(1));
        assert_eq!(identity["worker_generation"], 1);
        assert_eq!(
            identity["diagnostic_schema_version"],
            DIAGNOSTIC_SCHEMA_VERSION
        );
        assert_eq!(
            identity["git_revision"].as_str(),
            option_env!("WOW_WORKER_GIT_REVISION")
        );
        if let Some(rev) = identity["git_revision"].as_str() {
            assert!(matches!(rev.len(), 40 | 64));
            assert!(rev.bytes().all(|ch| ch.is_ascii_hexdigit()));
        }
    }

    #[tokio::test]
    async fn writer_failure_finishes_transport_while_reader_is_idle() {
        let (_reader_peer, reader) = tokio::io::duplex(64);
        let (writer, writer_peer) = tokio::io::duplex(64);
        drop(writer_peer);
        let (lane_tx, _lane_rx) = mpsc::channel(1);
        let (_proxy_tx, proxy_rx) = mpsc::channel(1);
        let diagnostics = DiagnosticLogger::new("test", []);
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            run_transport(
                (reader, writer),
                proxy_rx,
                None,
                &lane_tx,
                LaneId(1),
                WorkerGeneration(1),
                &diagnostics,
            ),
        )
        .await
        .expect("write failure must not wait for the idle reader");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("write worker control frame")
        );
    }

    #[test]
    fn worker_requires_and_preserves_the_separately_resolved_mmaps_path() {
        let common = [
            "--lane",
            "1",
            "--generation",
            "2",
            "--control",
            "127.0.0.1:1",
            "--maps-dir",
            "/fixture/terrain/maps",
        ];
        let config = parse_args(
            common
                .into_iter()
                .chain([
                    "--mmaps-dir",
                    "/fixture/nav/mesh",
                    "--vmaps-dir",
                    "/fixture/collision",
                ])
                .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(
            config.maps_dir,
            std::path::Path::new("/fixture/terrain/maps")
        );
        assert_eq!(config.mmaps_dir, std::path::Path::new("/fixture/nav/mesh"));
        assert_eq!(
            config.vmaps_dir.as_deref(),
            Some(std::path::Path::new("/fixture/collision"))
        );
        assert!(
            parse_args(
                common
                    .into_iter()
                    .chain(["--mmaps-dir", "/fixture/nav/mesh"])
                    .map(str::to_owned)
            )
            .unwrap()
            .vmaps_dir
            .is_none()
        );
        assert!(
            parse_args(common.into_iter().map(str::to_owned))
                .unwrap_err()
                .to_string()
                .contains("missing --mmaps-dir")
        );
    }

    #[tokio::test]
    async fn worker_executes_grounded_goal_deterministically_without_a_model_provider() {
        use wow_control_proto::WorkerToProxy;
        use wow_domain::{GameplayCommand, MissionId, PlanOrigin};
        use wow_state::ProtocolObservation;

        let args = Args {
            lane: LaneId(1),
            generation: WorkerGeneration(1),
            control: String::new(),
            maps_dir: Default::default(),
            mmaps_dir: Default::default(),
            vmaps_dir: None,
            dbc_dir: None,
            transport_routes: None,
            runtime_tuning: Default::default(),
            memory: None,
            development: None,
        };
        let lane = args.lane;
        let generation = args.generation;
        let diagnostics = DiagnosticLogger::new("offline-no-provider", []);
        let (mut supervisor, worker) = tokio::io::duplex(8192);
        let (worker_reader, worker_writer) = tokio::io::split(worker);
        let (lane_tx, lane_rx) = mpsc::channel(16);
        let (proxy_tx, proxy_rx) = mpsc::channel(16);
        let engine = LaneEngine::new(initial_state(&args), lane_rx, proxy_tx)
            .with_runtime_tuning(args.runtime_tuning);
        let engine_task = tokio::spawn(engine.run());
        let transport_task = tokio::spawn(async move {
            let result = run_transport(
                (worker_reader, worker_writer),
                proxy_rx,
                None,
                &lane_tx,
                lane,
                generation,
                &diagnostics,
            )
            .await;
            let _ = lane_tx.send(LaneMessage::Shutdown).await;
            result
        });

        let position = wow_domain::WorldPosition::default();
        let login = tokio::time::Instant::now();
        for frame in [
            SupervisorWire::Proxy(ProxyToWorker::observation(
                ProtocolObservation::EnteredWorld {
                    character_guid: 1,
                    position: Some(position),
                },
            )),
            SupervisorWire::Proxy(ProxyToWorker::observation(
                ProtocolObservation::EntityUpsert {
                    entity: wow_state::entities::EntityState {
                        id: wow_domain::EntityId(1),
                        kind: wow_state::entities::EntityKind::Player,
                        position: Some(position),
                        health: Some((10, 10)),
                        ..Default::default()
                    },
                },
            )),
            SupervisorWire::Proxy(ProxyToWorker::observation(
                ProtocolObservation::QuestProgress {
                    quest: 42,
                    objectives: vec![0],
                    complete: false,
                },
            )),
            SupervisorWire::Command(SupervisorCommand::ReplaceMission {
                lane,
                mission: Mission::goal(MissionId(7), "Check my active objective"),
            }),
            SupervisorWire::Command(SupervisorCommand::StartLane(lane)),
        ] {
            write_frame(&mut supervisor, &frame).await.unwrap();
        }

        let action = tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                match read_frame::<_, WorkerWire>(&mut supervisor).await.unwrap() {
                    WorkerWire::Proxy(WorkerToProxy::Action(action)) => break action,
                    WorkerWire::Event(WorkerEvent::Heartbeat { .. }) => {}
                    other => panic!("unexpected no-provider worker frame: {other:?}"),
                }
            }
        })
        .await
        .expect("a grounded quest action should not wait for a provider");

        assert!(login.elapsed() >= Duration::from_secs(3));
        assert_eq!(action.command(), &GameplayCommand::QueryQuest { quest: 42 });
        assert_eq!(action.origin(), PlanOrigin::SystemPolicy);

        write_frame(
            &mut supervisor,
            &SupervisorWire::Command(SupervisorCommand::Shutdown),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), transport_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), engine_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn held_world_transfer_does_not_report_logout_but_disconnect_does() {
        use wow_domain::{MovementEpoch, OwnershipGeneration, WorldPosition};
        use wow_state::ProtocolObservation;
        let (mut supervisor, reader) = tokio::io::duplex(4096);
        let lane = LaneId(1);
        let owner = |held: bool| {
            SupervisorWire::Proxy(ProxyToWorker::OwnershipChanged(
                wow_control_proto::OwnershipSnapshot {
                    generation: OwnershipGeneration(3),
                    movement_epoch: MovementEpoch(9),
                    player_present: false,
                    bot_allowed: !held,
                    world_transfer_held: held,
                },
            ))
        };
        let session = |connected, in_world| {
            SupervisorWire::Proxy(ProxyToWorker::SessionState {
                connected,
                in_world,
            })
        };
        for frame in [
            owner(true),
            session(true, false),
            SupervisorWire::Proxy(ProxyToWorker::observation(
                ProtocolObservation::WorldChanged {
                    character_guid: 1,
                    position: WorldPosition {
                        map: 2,
                        ..Default::default()
                    },
                },
            )),
            owner(false),
            session(true, true),
            owner(true),
            session(false, false),
        ] {
            write_frame(&mut supervisor, &frame).await.unwrap();
        }
        drop(supervisor);
        let (tx, mut rx) = mpsc::channel(10);
        read_control(
            reader,
            &tx,
            lane,
            WorkerGeneration(1),
            &DiagnosticLogger::new("test", []),
        )
        .await
        .unwrap();
        assert!(matches!(
            rx.try_recv().unwrap(),
            LaneMessage::Ownership {
                world_transfer_held: true,
                ..
            }
        ));
        assert!(
            matches!(rx.try_recv().unwrap(), LaneMessage::Observation(ProtocolObservation::WorldChanged { position, .. }) if position.map == 2)
        );
        assert!(matches!(
            rx.try_recv().unwrap(),
            LaneMessage::Ownership {
                world_transfer_held: false,
                ..
            }
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            LaneMessage::Ownership {
                world_transfer_held: true,
                ..
            }
        ));
        assert!(matches!(
            rx.try_recv().unwrap(),
            LaneMessage::Observation(ProtocolObservation::LeftWorld)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn start_lane_removes_only_the_startup_pause() {
        let (mut supervisor, reader) = tokio::io::duplex(512);
        let lane = LaneId(1);
        write_frame(
            &mut supervisor,
            &SupervisorWire::Command(SupervisorCommand::StartLane(lane)),
        )
        .await
        .unwrap();
        drop(supervisor);
        let (lane_tx, mut lane_rx) = mpsc::channel(2);
        let diagnostics = DiagnosticLogger::new("test", []);
        read_control(reader, &lane_tx, lane, WorkerGeneration(1), &diagnostics)
            .await
            .unwrap();
        assert!(matches!(
            lane_rx.try_recv().unwrap(),
            LaneMessage::UpdatePause { set, clear } if set.is_empty() && clear == PauseReasons::STARTUP_GATE
        ));
        assert!(matches!(
            lane_rx.try_recv().unwrap(),
            LaneMessage::SetActivation(ActivationStage::Act)
        ));
    }
}
