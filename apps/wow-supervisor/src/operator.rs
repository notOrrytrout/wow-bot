//! Owner-only local control. Slow clients do not block other clients or dispatch.
use super::*;
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs,
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{UnixListener, UnixStream},
    task::JoinSet,
    time::timeout,
};
use wow_control_proto::{OperatorOperation as Op, OperatorRequest};
#[cfg(test)]
use wow_domain::PauseReasons;
use wow_supervisor::control_service::{operator_pause_route_state, queue_operator_pause};

const PROTOCOL_VERSION: u8 = 1;
const MAX_CLIENTS: usize = 16;
const MAX_REQUEST_BYTES: usize = 4096;

const READ_DEADLINE: Duration = Duration::from_secs(2);
const ACK_DEADLINE: Duration = Duration::from_secs(1);
const WRITE_DEADLINE: Duration = Duration::from_secs(1);

pub(super) struct WorkerRoute {
    pub commands: mpsc::Sender<SupervisorCommand>,
    pub generation: WorkerGeneration,
}

struct Operator {
    receipts: Arc<super::receipts::Receipts>,
    lanes: Vec<(LaneId, String)>,
    routes: Vec<TerminalRoute>,
    worker_routes: HashMap<LaneId, WorkerRoute>,
    status: Value,
    debug_actions_enabled: bool,
}

impl Operator {
    fn operator_status(&self, selected: Option<LaneId>) -> Value {
        let mut result = self.status.clone();
        result["pause_command_routes"] = json!(self.lanes.iter().map(|(lane, _)| {
            json!({"lane": lane, "state": operator_pause_route_state(self.worker_routes.get(lane).map(|route| &route.commands)).as_str(), "worker_generation": self.worker_routes.get(lane).map(|route| route.generation.get())})
        }).collect::<Vec<_>>());
        if let Some(lane) = selected {
            result["lane"] = json!(lane);
        }
        result
    }

    async fn handle(&self, request: OperatorRequest) -> Value {
        if request.version != PROTOCOL_VERSION {
            return json!({"error":"unsupported_version"});
        }
        let Some(key) = request.selector else {
            return match request.operation {
                Op::Status => self.operator_status(None),
                Op::ActionStatus { request_id } => {
                    let matches: Vec<_> = self
                        .lanes
                        .iter()
                        .flat_map(|(lane, _)| self.receipts.query(*lane, Some(request_id), 1))
                        .collect();
                    if matches.len() > 1 {
                        json!({"error":"ambiguous_request"})
                    } else {
                        json!({"receipt":matches.into_iter().next()})
                    }
                }
                Op::ActionHistory { limit } if self.lanes.len() == 1 => {
                    json!({"receipts":self.receipts.query(self.lanes[0].0, None, limit)})
                }
                _ => json!({"error":"selector_required"}),
            };
        };
        let parsed_lane = key.parse::<u64>().ok();
        let mut matches = self.lanes.iter().filter(|(lane, bot)| {
            parsed_lane == Some(lane.get()) || (!key.is_empty() && bot.eq_ignore_ascii_case(&key))
        });
        let Some((lane, _)) = matches.next() else {
            return json!({"error":"unknown_lane"});
        };
        if matches.next().is_some() {
            return json!({"error":"ambiguous_lane"});
        }
        let lane = *lane;
        match request.operation {
            Op::Status => self.operator_status(Some(lane)),
            Op::Pause | Op::Resume => {
                // Admission is not evidence of an applied worker state. A
                // slow or unavailable lane must not return a success receipt.
                if queue_operator_pause(
                    self.worker_routes.get(&lane).map(|route| &route.commands),
                    lane,
                    matches!(request.operation, Op::Pause),
                )
                .is_err()
                {
                    return json!({"error":"dispatch_unavailable"});
                }
                json!({"queued":true,"lane":lane})
            }
            Op::Auto => self.terminal(lane, ".bot on", false, false).await,
            Op::Manual => self.terminal(lane, ".bot off", false, false).await,
            Op::Quest => self.terminal(lane, ".bot quest", false, false).await,
            Op::Clear => self.terminal(lane, ".bot clear", false, false).await,
            Op::ActionStatus { request_id } => {
                json!({"receipt":self.receipts.query(lane, Some(request_id), 1).into_iter().next()})
            }
            Op::ActionHistory { limit } => {
                json!({"receipts":self.receipts.query(lane, None, limit)})
            }
            Op::CaptureStart { label } => self.capture(lane, ".log start", label).await,
            Op::CaptureMark { label } => self.capture(lane, ".log mark", label).await,
            Op::CaptureStatus => self.capture(lane, ".log status", None).await,
            Op::CaptureStop => self.capture(lane, ".log stop", None).await,
            Op::AttendedChat {
                command,
                confirm_forget,
            } => {
                use wow_proxy::commands::{
                    self as chat_commands, LocalCommand, bot::BotCommand, log::LogCommand,
                };
                if command.len() > 640 || command.chars().any(char::is_control) {
                    return json!({"error":"invalid_arguments"});
                }
                match chat_commands::parse(&command, wow_domain::MissionId(0)) {
                    Ok(Some(LocalCommand::Bot(BotCommand::Forget))) if !confirm_forget => {
                        json!({"error":"confirmation_required"})
                    }
                    Ok(Some(LocalCommand::Bot(_))) => {
                        self.terminal(lane, &command, true, true).await
                    }
                    Ok(Some(LocalCommand::Log(log))) => {
                        let (text, label) = match log {
                            LogCommand::Start(label) => (".log start", label),
                            LogCommand::Mark(label) => (".log mark", label),
                            LogCommand::Status => (".log status", None),
                            LogCommand::Stop => (".log stop", None),
                            LogCommand::Help => (".log help", None),
                        };
                        self.capture(lane, text, label).await
                    }
                    #[cfg(debug_assertions)]
                    Ok(Some(LocalCommand::DebugSay(_) | LocalCommand::DebugGm(_))) => {
                        json!({"error":"invalid_arguments"})
                    }
                    Ok(None) => json!({"error":"invalid_arguments"}),
                    Err(detail) => json!({"error":"local_command_failed","detail":detail}),
                }
            }
            #[cfg(debug_assertions)]
            Op::DebugChatSay { text } => {
                if !self.debug_actions_enabled {
                    return json!({"error":"debug_actions_disabled"});
                }
                let command = match wow_proxy::commands::debug_chat::format_command(&text) {
                    Ok(command) => command,
                    Err(_) => return json!({"error":"invalid_arguments"}),
                };
                self.terminal(lane, &command, true, false).await
            }
            #[cfg(debug_assertions)]
            Op::DebugGmCommand { command } => {
                if !self.debug_actions_enabled {
                    return json!({"error":"debug_actions_disabled"});
                }
                let formatted = match wow_proxy::commands::debug_chat::format_gm_command(&command) {
                    Ok(command) => command,
                    Err(_) => return json!({"error":"invalid_arguments"}),
                };
                self.terminal(lane, &formatted, true, false).await
            }
            Op::DebugAction(request) => {
                if !self.debug_actions_enabled {
                    return json!({"error":"debug_actions_disabled"});
                }
                if Some(request.expected_run_id.as_str()) != self.status["run_id"].as_str() {
                    return json!({"error":"debug_session_changed"});
                }
                if !request.authorization_current(Millis::wall_clock_now().0) {
                    return json!({"error":"debug_action_expired"});
                }
                let request_id = request.request_id;
                let Some(route) = self.worker_routes.get(&lane) else {
                    return json!({"error":"dispatch_unavailable"});
                };
                if route.generation != request.expected_worker {
                    return json!({"error":"debug_session_changed"});
                }
                let Ok(permit) = route.commands.try_reserve() else {
                    return json!({"error":"dispatch_unavailable"});
                };
                if let Err(error) = self.receipts.queue(lane, &request) {
                    return json!({"error":error});
                }
                permit.send(SupervisorCommand::DebugAction { lane, request });
                json!({"queued":true,"phase":"queued","applied":null,"lane":lane,"request_id":request_id,"run_id":self.status["run_id"]})
            }
        }
    }

    async fn capture(&self, lane: LaneId, command: &str, label: Option<String>) -> Value {
        if label
            .as_deref()
            .is_some_and(|label| !wow_control_proto::valid_capture_label(label))
        {
            return json!({"error":"invalid_arguments"});
        }
        let text = match label {
            Some(label) => format!("{command} {label}"),
            None => command.to_owned(),
        };
        self.terminal(lane, &text, true, false).await
    }

    async fn terminal(
        &self,
        lane: LaneId,
        text: &str,
        detailed: bool,
        attended_only: bool,
    ) -> Value {
        let Some(route) = self.routes.iter().find(|r| r.lane == lane) else {
            return json!({"error":"character_unavailable"});
        };
        let (reply, response) = oneshot::channel();
        if route
            .sender
            .try_send(TerminalBotCommand {
                text: text.into(),
                attended_only,
                reply,
            })
            .is_err()
        {
            return json!({"error":"dispatch_unavailable"});
        }
        match timeout(ACK_DEADLINE, response).await {
            Ok(Ok(Ok(messages))) if detailed => {
                json!({"queued":true,"outcome":"accepted","lane":lane,"message":messages.join("\n")})
            }
            Ok(Ok(Err(message))) if detailed => {
                json!({"error":"local_command_failed","lane":lane,"detail":message})
            }
            Ok(Ok(Ok(_))) => json!({"queued":true,"outcome":"accepted","lane":lane}),
            Ok(Ok(Err(_))) => json!({"error":"command_rejected","lane":lane}),
            // A dropped or delayed reply does not cancel a command already in the queue.
            Ok(Err(_)) | Err(_) => json!({"queued":true,"outcome":"unknown","lane":lane}),
        }
    }

    async fn serve(&self, mut stream: UnixStream, owner: u32) -> io::Result<()> {
        if stream.peer_cred()?.uid() != owner {
            return Ok(());
        }
        let mut buf = Vec::new();
        let read = timeout(
            READ_DEADLINE,
            (&mut stream)
                .take((MAX_REQUEST_BYTES + 1) as u64)
                .read_to_end(&mut buf),
        )
        .await;
        let mut reply = match read {
            Err(_) => json!({"error":"timeout"}),
            Ok(Err(error)) => return Err(error),
            Ok(Ok(_)) if buf.len() > MAX_REQUEST_BYTES => json!({"error":"invalid_request"}),
            Ok(Ok(_)) => match serde_json::from_slice(&buf) {
                Ok(request) => self.handle(request).await,
                Err(_) => json!({"error":"invalid_request"}),
            },
        };
        reply["version"] = json!(PROTOCOL_VERSION);
        timeout(
            WRITE_DEADLINE,
            stream.write_all(reply.to_string().as_bytes()),
        )
        .await??;
        Ok(())
    }
}

pub struct Endpoint {
    path: PathBuf,
    device: u64,
    inode: u64,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.task.abort();
        remove_own_socket(&self.path, self.device, self.inode);
    }
}

fn remove_own_socket(path: &Path, device: u64, inode: u64) {
    if fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.file_type().is_socket() && meta.dev() == device && meta.ino() == inode
    }) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
fn test_route(commands: mpsc::Sender<SupervisorCommand>) -> WorkerRoute {
    WorkerRoute {
        commands,
        generation: WorkerGeneration(1),
    }
}

#[cfg(test)]
pub fn listen(
    state: &Path,
    run: &str,
    config: &AppConfig,
    routes: &HashMap<String, Vec<TerminalRoute>>,
    worker_routes: HashMap<LaneId, mpsc::Sender<SupervisorCommand>>,
    debug_actions_enabled: bool,
) -> io::Result<Endpoint> {
    let worker_routes = worker_routes
        .into_iter()
        .map(|(lane, commands)| (lane, test_route(commands)))
        .collect();
    listen_with_receipts(
        state,
        run,
        config,
        routes,
        worker_routes,
        debug_actions_enabled,
        Default::default(),
    )
}
pub fn listen_with_receipts(
    state: &Path,
    run: &str,
    config: &AppConfig,
    routes: &HashMap<String, Vec<TerminalRoute>>,
    worker_routes: HashMap<LaneId, WorkerRoute>,
    debug_actions_enabled: bool,
    receipts: Arc<super::receipts::Receipts>,
) -> io::Result<Endpoint> {
    let dir = state.join("operator");
    wow_infra::security::paths::reject_symlink_path(&dir)?;
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = dir.symlink_metadata()?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other("operator directory must be private"));
    }
    let path = dir.join("ctl");
    // Never remove an existing path: a failed connection is not proof that
    // another supervisor does not own or is not still starting the endpoint.
    let listener = UnixListener::bind(&path).map_err(|e| {
        if e.kind() == io::ErrorKind::AddrInUse {
            io::Error::new(
                e.kind(),
                "operator path is in use; remove a stale socket only with all supervisors stopped",
            )
        } else {
            e
        }
    })?;
    let socket = path.symlink_metadata()?;
    let (device, inode, owner) = (socket.dev(), socket.ino(), socket.uid());
    if !socket.file_type().is_socket() || owner != meta.uid() {
        remove_own_socket(&path, device, inode);
        return Err(io::Error::other("operator directory owner mismatch"));
    }
    if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600)) {
        remove_own_socket(&path, device, inode);
        return Err(error);
    }

    let lanes = config
        .accounts
        .iter()
        .filter(|a| a.enabled)
        .map(|a| (a.lane, effective_bot_id(a).to_owned()))
        .collect::<Vec<_>>();
    let status = json!({"version":PROTOCOL_VERSION,"run_id":run,"pid":std::process::id(),"debug_actions_enabled":debug_actions_enabled,"debug_receipts":true,"lanes":lanes.iter().map(|l|l.0).collect::<Vec<_>>(),
        "config":{"worker_queue":config.runtime.worker_queue,"handshake_timeout_ms":config.runtime.handshake_timeout_ms,"tuning":config.runtime.runtime_tuning}});
    let op = Arc::new(Operator {
        receipts,
        lanes,
        status,
        routes: routes.values().flatten().cloned().collect(),
        worker_routes,
        debug_actions_enabled,
    });
    let task = tokio::spawn(async move {
        let mut clients = JoinSet::new();
        let mut admitted: VecDeque<tokio::task::AbortHandle> = VecDeque::new();
        loop {
            tokio::select! {
                biased;
                result = clients.join_next_with_id(), if !clients.is_empty() => {
                    if let Some(result) = result {
                        let id = match result {
                            Ok((id, ())) => id,
                            Err(error) => error.id(),
                        };
                        admitted.retain(|client| client.id() != id);
                    }
                }
                accept = listener.accept() => {
                    match accept {
                        Ok((stream, _)) => {
                            // Same-owner resource pressure is an explicit cancellation
                            // of the oldest client. This bounds pressure in addition
                            // to per-client I/O deadlines; neither mechanism cancels
                            // a command already admitted to a lane.
                            if !stream.peer_cred().is_ok_and(|cred| cred.uid() == owner) {
                                continue;
                            }
                            if admitted.len() == MAX_CLIENTS
                                && let Some(oldest) = admitted.pop_front()
                            {
                                oldest.abort();
                            }
                            let op = Arc::clone(&op);
                            let client = clients.spawn(async move { let _ = op.serve(stream, owner).await; });
                            admitted.push_back(client);
                        }
                        Err(error) => {
                            tracing::warn!(%error, "operator listener failed");
                            break;
                        }
                    }
                }
            }
        }
    });
    Ok(Endpoint {
        path,
        device,
        inode,
        task,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_ROOT: AtomicUsize = AtomicUsize::new(0);

    struct TestRoot(PathBuf);

    impl TestRoot {
        fn new() -> Self {
            // Keep socket names within sockaddr_un on macOS, with no /tmp symlink.
            let root = fs::canonicalize("/tmp").unwrap().join(format!(
                "wowctl-{}-{}",
                std::process::id(),
                NEXT_ROOT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
            Self(root)
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn config() -> AppConfig {
        let mut config = AppConfig::default();
        config.accounts.push(
            serde_json::from_value(json!({
                "lane":2,"account":1,"account_name":"synthetic","bot_id":"sample",
                "password":"never-export","character":"test"
            }))
            .unwrap(),
        );
        config
    }

    async fn raw(path: &Path, bytes: &[u8]) -> Value {
        let mut client = UnixStream::connect(path).await.unwrap();
        client.write_all(bytes).await.unwrap();
        client.shutdown().await.unwrap();
        let mut data = String::new();
        client.read_to_string(&mut data).await.unwrap();
        assert!(!data.contains("never-export"));
        assert!(!data.contains("synthetic"));
        serde_json::from_str(&data).unwrap()
    }

    async fn send(path: &Path, operation: Op, selector: &str) -> Value {
        raw(
            path,
            &serde_json::to_vec(&OperatorRequest {
                version: PROTOCOL_VERSION,
                operation,
                selector: Some(selector.into()),
            })
            .unwrap(),
        )
        .await
    }

    #[tokio::test]
    async fn operator_handles_numeric_aliases_without_silently_selecting_the_wrong_lane() {
        let (tx, mut rx) = mpsc::channel(1);
        let operator = Operator {
            lanes: vec![(LaneId(2), "004".into()), (LaneId(3), "2".into())],
            routes: Vec::new(),
            worker_routes: HashMap::from([(LaneId(2), test_route(tx))]),
            status: json!({}),
            debug_actions_enabled: false,
            receipts: Default::default(),
        };
        let pause = |selector: &str| OperatorRequest {
            version: PROTOCOL_VERSION,
            operation: Op::Pause,
            selector: Some(selector.into()),
        };
        assert_eq!(operator.handle(pause("2")).await["error"], "ambiguous_lane");
        assert!(rx.try_recv().is_err());
        assert_eq!(operator.handle(pause("004")).await["lane"], 2);
    }

    #[tokio::test]
    async fn status_observes_current_pause_channel_without_claiming_worker_readiness() {
        let lane = LaneId(2);
        let (sender, receiver) = mpsc::channel(1);
        let operator = Operator {
            lanes: vec![(lane, "fixture".into()), (LaneId(3), "absent".into())],
            routes: Vec::new(),
            worker_routes: HashMap::from([(lane, test_route(sender))]),
            status: json!({"lanes":[2,3]}),
            debug_actions_enabled: false,
            receipts: Default::default(),
        };
        let status = |selector| OperatorRequest {
            version: PROTOCOL_VERSION,
            operation: Op::Status,
            selector,
        };
        assert_eq!(
            operator.handle(status(None)).await["pause_command_routes"],
            json!([{"lane":2,"state":"open","worker_generation":1},{"lane":3,"state":"missing","worker_generation":null}])
        );
        drop(receiver);
        let selected = operator.handle(status(Some("fixture".into()))).await;
        assert_eq!(selected["lane"], 2);
        assert_eq!(selected["pause_command_routes"][0]["state"], "closed");
    }

    #[test]
    fn legacy_blank_bot_id_has_the_same_fallback_for_worker_and_operator() {
        let mut config = config();
        config.accounts[0].bot_id.clear();
        assert_eq!(effective_bot_id(&config.accounts[0]), "synthetic");
    }

    #[tokio::test]
    async fn saturated_lane_does_not_delay_pause_to_another_lane() {
        let (blocked_tx, mut blocked_rx) = mpsc::channel(1);
        let (ready_tx, mut ready_rx) = mpsc::channel(1);
        blocked_tx
            .try_send(SupervisorCommand::StartLane(LaneId(1)))
            .unwrap();
        let operator = Operator {
            lanes: vec![(LaneId(1), "blocked".into()), (LaneId(2), "ready".into())],
            routes: Vec::new(),
            worker_routes: HashMap::from([
                (LaneId(1), test_route(blocked_tx)),
                (LaneId(2), test_route(ready_tx)),
            ]),
            status: json!({}),
            debug_actions_enabled: false,
            receipts: Default::default(),
        };
        let pause = |selector: &str| OperatorRequest {
            version: PROTOCOL_VERSION,
            operation: Op::Pause,
            selector: Some(selector.into()),
        };
        let blocked = operator.handle(pause("blocked")).await;
        assert_eq!(blocked["error"], "dispatch_unavailable");
        let ready = operator.handle(pause("ready")).await;
        assert_eq!(ready["queued"], true);
        assert!(
            matches!(ready_rx.try_recv(), Ok(SupervisorCommand::UpdatePause {
            lane: LaneId(2), set, clear
        }) if set == PauseReasons::OPERATOR && clear.is_empty())
        );

        assert!(matches!(
            blocked_rx.try_recv(),
            Ok(SupervisorCommand::StartLane(LaneId(1)))
        ));
        assert!(matches!(
            blocked_rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(operator.handle(pause("blocked")).await["queued"], true);
        assert!(
            matches!(blocked_rx.try_recv(), Ok(SupervisorCommand::UpdatePause { lane: LaneId(1), set, clear }) if set == PauseReasons::OPERATOR && clear.is_empty())
        );
    }

    #[tokio::test]
    async fn control_socket_resolves_aliases_and_only_toggles_operator_pause() {
        let root = TestRoot::new();
        let (tx, mut rx) = mpsc::channel(4);
        let server = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx)]),
            false,
        )
        .unwrap();
        assert_eq!(send(&server.path, Op::Status, "SAMPLE").await["lane"], 2);
        assert_eq!(
            send(&server.path, Op::Pause, "synthetic").await["error"],
            "unknown_lane"
        );
        assert_eq!(send(&server.path, Op::Pause, "2").await["queued"], true);
        assert!(
            matches!(rx.try_recv(), Ok(SupervisorCommand::UpdatePause {lane: LaneId(2), set, clear}) if set == PauseReasons::OPERATOR && clear.is_empty())
        );
        assert_eq!(
            send(&server.path, Op::Resume, "sample").await["queued"],
            true
        );
        assert!(
            matches!(rx.try_recv(), Ok(SupervisorCommand::UpdatePause {lane: LaneId(2), set, clear}) if set.is_empty() && clear == PauseReasons::OPERATOR)
        );
        let path = server.path.clone();
        drop(server);
        assert!(!path.exists());
    }

    fn cast_self() -> Op {
        Op::DebugAction(wow_domain::DebugGameplayRequest {
            request_id: 7,
            expected_run_id: "test-run".into(),
            expected_worker: WorkerGeneration(1),
            expires_unix_ms: Millis::wall_clock_now().0
                + wow_domain::DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
            action: wow_domain::DebugGameplayAction::CastSelf { spell: 31 },
        })
    }

    #[tokio::test]
    async fn debug_command_is_disabled_by_default() {
        let root = TestRoot::new();
        let (tx, mut rx) = mpsc::channel(4);
        let server = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx)]),
            false,
        )
        .unwrap();
        assert_eq!(
            send(&server.path, Op::Status, "sample").await["debug_actions_enabled"],
            false
        );
        assert_eq!(
            send(&server.path, cast_self(), "sample").await["error"],
            "debug_actions_disabled"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn debug_controls_use_existing_one_lane_admission_and_queue_only_receipts() {
        let root = TestRoot::new();
        let (tx, mut rx) = mpsc::channel(8);
        let server = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx)]),
            true,
        )
        .unwrap();
        for (id, action, kind) in [
            (
                61,
                wow_domain::DebugGameplayAction::Hold { seconds: 10 },
                "hold",
            ),
            (
                62,
                wow_domain::DebugGameplayAction::Posture {
                    posture: wow_domain::DebugPosture::Sit,
                },
                "posture",
            ),
            (
                63,
                wow_domain::DebugGameplayAction::ReplanRoute {},
                "replan_route",
            ),
        ] {
            let request = wow_domain::DebugGameplayRequest {
                request_id: id,
                expected_run_id: "test-run".into(),
                expected_worker: WorkerGeneration(1),
                expires_unix_ms: Millis::wall_clock_now().0
                    + wow_domain::DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
                action,
            };
            assert_eq!(
                send(&server.path, Op::DebugAction(request.clone()), "all").await["error"],
                "unknown_lane"
            );
            let result = send(&server.path, Op::DebugAction(request.clone()), "sample").await;
            assert_eq!(result["queued"], true);
            assert!(result["applied"].is_null());
            assert!(
                matches!(rx.try_recv(), Ok(SupervisorCommand::DebugAction {lane: LaneId(2), request: got}) if got == request)
            );
            let receipt = send(&server.path, Op::ActionStatus { request_id: id }, "sample").await;
            assert_eq!(receipt["receipt"]["action_type"], kind);
            assert_eq!(receipt["receipt"]["phase"], "queued");
            assert_eq!(
                send(&server.path, Op::DebugAction(request), "sample").await["error"],
                "duplicate_request"
            );
        }
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn debug_emote_uses_same_opt_in_single_lane_and_receipt_admission() {
        let root = TestRoot::new();
        let (tx, mut rx) = mpsc::channel(4);
        let emote_request = wow_domain::DebugGameplayRequest {
            request_id: 42,
            expected_run_id: "test-run".into(),
            expected_worker: WorkerGeneration(1),
            expires_unix_ms: Millis::wall_clock_now().0
                + wow_domain::DebugGameplayRequest::OPERATOR_AUTHORIZATION_MS,
            action: wow_domain::DebugGameplayAction::Emote {
                emote: wow_domain::DebugEmote::Wave,
            },
        };
        let disabled = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx.clone())]),
            false,
        )
        .unwrap();
        assert_eq!(
            send(
                &disabled.path,
                Op::DebugAction(emote_request.clone()),
                "sample"
            )
            .await["error"],
            "debug_actions_disabled"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        drop(disabled);
        let root = TestRoot::new();
        let enabled = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx)]),
            true,
        )
        .unwrap();
        let without_selector = OperatorRequest {
            version: PROTOCOL_VERSION,
            operation: Op::DebugAction(emote_request.clone()),
            selector: None,
        };
        assert_eq!(
            raw(
                &enabled.path,
                &serde_json::to_vec(&without_selector).unwrap()
            )
            .await["error"],
            "selector_required"
        );
        assert_eq!(
            send(&enabled.path, Op::DebugAction(emote_request.clone()), "all").await["error"],
            "unknown_lane"
        );
        let mut stale = emote_request.clone();
        stale.expected_worker = WorkerGeneration(0);
        assert_eq!(
            send(&enabled.path, Op::DebugAction(stale), "sample").await["error"],
            "debug_session_changed"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let result = send(
            &enabled.path,
            Op::DebugAction(emote_request.clone()),
            "sample",
        )
        .await;
        assert_eq!(result["queued"], true);
        assert!(result["applied"].is_null());
        assert!(
            matches!(rx.try_recv(), Ok(SupervisorCommand::DebugAction { lane: LaneId(2), request }) if request.request_id == 42 && request.expected_worker == WorkerGeneration(1) && request.action == emote_request.action)
        );
        assert_eq!(
            send(&enabled.path, Op::DebugAction(emote_request), "sample").await["error"],
            "duplicate_request"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        let receipt = send(&enabled.path, Op::ActionStatus { request_id: 42 }, "sample").await;
        assert_eq!(receipt["receipt"]["action_type"], "emote");
        assert_eq!(receipt["receipt"]["phase"], "queued");
    }

    #[tokio::test]
    async fn debug_command_requires_one_lane_matching_run_and_worker_generation() {
        let root = TestRoot::new();
        let (tx, mut rx) = mpsc::channel(4);
        let server = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx)]),
            true,
        )
        .unwrap();

        let without_selector = OperatorRequest {
            version: PROTOCOL_VERSION,
            operation: cast_self(),
            selector: None,
        };
        assert_eq!(
            raw(
                &server.path,
                &serde_json::to_vec(&without_selector).unwrap()
            )
            .await["error"],
            "selector_required"
        );
        assert_eq!(
            send(&server.path, cast_self(), "all").await["error"],
            "unknown_lane"
        );
        for expires in [0, u64::MAX] {
            let Op::DebugAction(mut stale) = cast_self() else {
                unreachable!()
            };
            stale.expires_unix_ms = expires;
            assert_eq!(
                send(&server.path, Op::DebugAction(stale), "sample").await["error"],
                "debug_action_expired"
            );
        }
        let status = send(&server.path, Op::ActionStatus { request_id: 7 }, "sample").await;
        assert!(status["receipt"].is_null());
        let Op::DebugAction(mut wrong_worker) = cast_self() else {
            unreachable!()
        };
        wrong_worker.expected_worker = WorkerGeneration(0);
        assert_eq!(
            send(&server.path, Op::DebugAction(wrong_worker), "sample").await["error"],
            "debug_session_changed"
        );
        let Op::DebugAction(mut wrong_run) = cast_self() else {
            unreachable!()
        };
        wrong_run.expected_run_id = "other-run".into();
        assert_eq!(
            send(&server.path, Op::DebugAction(wrong_run), "sample").await["error"],
            "debug_session_changed"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));

        let Op::DebugAction(expected) = cast_self() else {
            unreachable!()
        };
        let result = send(&server.path, Op::DebugAction(expected.clone()), "sample").await;
        assert_eq!(result["queued"], true);
        assert!(result["applied"].is_null());
        assert_eq!(result["request_id"], 7);
        assert_eq!(result["run_id"], "test-run");
        assert!(matches!(rx.try_recv(), Ok(SupervisorCommand::DebugAction {
            lane: LaneId(2), request
        }) if request == expected));
    }

    #[tokio::test]
    async fn idle_client_does_not_block_status_or_oversized_request_rejection() {
        let root = TestRoot::new();
        let (tx, _) = mpsc::channel(4);
        let server = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx)]),
            false,
        )
        .unwrap();
        let mut idle = Vec::new();
        for _ in 0..MAX_CLIENTS {
            idle.push(UnixStream::connect(&server.path).await.unwrap());
        }
        let status = timeout(
            Duration::from_secs(1),
            send(&server.path, Op::Status, "sample"),
        )
        .await
        .unwrap();
        assert_eq!(status["run_id"], "test-run");
        let mut byte = [0u8; 1];
        assert_eq!(idle[0].read(&mut byte).await.unwrap(), 0);
        assert_eq!(
            raw(&server.path, &vec![b' '; MAX_REQUEST_BYTES + 1]).await["error"],
            "invalid_request"
        );
    }

    #[tokio::test]
    async fn partial_request_expires_before_dispatch() {
        let root = TestRoot::new();
        let (tx, mut rx) = mpsc::channel(1);
        let server = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx)]),
            false,
        )
        .unwrap();
        let mut client = UnixStream::connect(&server.path).await.unwrap();
        let req = OperatorRequest {
            version: PROTOCOL_VERSION,
            operation: Op::Pause,
            selector: Some("sample".into()),
        };
        client
            .write_all(&serde_json::to_vec(&req).unwrap())
            .await
            .unwrap();
        // Never send EOF. Even valid JSON is not a complete operator frame.
        let mut reply = String::new();
        timeout(
            READ_DEADLINE + Duration::from_secs(2),
            client.read_to_string(&mut reply),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&reply).unwrap()["error"],
            "timeout"
        );
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }
    #[tokio::test]
    async fn queued_terminal_command_with_late_ack_is_unknown_and_not_reissued() {
        let root = TestRoot::new();
        let (tx, _) = mpsc::channel(4);
        let (sender, mut receiver) = mpsc::channel(1);
        let routes = HashMap::from([(
            "test".into(),
            vec![TerminalRoute {
                character: "test".into(),
                lane: LaneId(2),
                sender,
            }],
        )]);
        let server = listen(
            &root.0,
            "test-run",
            &config(),
            &routes,
            HashMap::from([(LaneId(2), tx)]),
            false,
        )
        .unwrap();
        // Keep the responder alive through the deadline; no reply or queue
        // closure can settle the outcome. The command must not be reissued.
        let (reply, command) =
            tokio::join!(send(&server.path, Op::Auto, "sample"), receiver.recv());
        let command = command.unwrap();
        assert_eq!(command.text, ".bot on");
        assert!(command.reply.send(Ok(vec![])).is_err());
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(reply["queued"], true);
        assert_eq!(reply["outcome"], "unknown");
    }

    #[tokio::test]
    async fn rejects_public_or_redirected_operator_directory() {
        let root = TestRoot::new();
        let (tx, _) = mpsc::channel(4);
        let dir = root.0.join("operator");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            listen(
                &root.0,
                "test-run",
                &config(),
                &HashMap::new(),
                HashMap::from([(LaneId(2), tx.clone())]),
                false
            )
            .is_err()
        );
        fs::remove_dir(&dir).unwrap();

        let private = root.0.join("private");
        fs::DirBuilder::new().mode(0o700).create(&private).unwrap();
        std::os::unix::fs::symlink(&private, &dir).unwrap();
        assert!(
            listen(
                &root.0,
                "test-run",
                &config(),
                &HashMap::new(),
                HashMap::from([(LaneId(2), tx)]),
                false
            )
            .is_err()
        );
        assert!(!private.join("ctl").exists());
    }

    #[tokio::test]
    async fn dropping_server_does_not_unlink_replacement_file() {
        let root = TestRoot::new();
        let (tx, _) = mpsc::channel(4);
        let server = listen(
            &root.0,
            "test-run",
            &config(),
            &HashMap::new(),
            HashMap::from([(LaneId(2), tx)]),
            false,
        )
        .unwrap();
        let path = server.path.clone();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"replacement").unwrap();
        drop(server);
        assert_eq!(fs::read(path).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn existing_socket_is_never_replaced() {
        let root = TestRoot::new();
        let (tx, _) = mpsc::channel(4);
        let dir = root.0.join("operator");
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let path = dir.join("ctl");
        let listener = UnixListener::bind(&path).unwrap();
        let inode = path.symlink_metadata().unwrap().ino();
        assert!(
            listen(
                &root.0,
                "test-run",
                &config(),
                &HashMap::new(),
                HashMap::from([(LaneId(2), tx.clone())]),
                false
            )
            .is_err()
        );
        drop(listener);
        assert!(
            listen(
                &root.0,
                "test-run",
                &config(),
                &HashMap::new(),
                HashMap::from([(LaneId(2), tx)]),
                false
            )
            .is_err()
        );
        assert_eq!(path.symlink_metadata().unwrap().ino(), inode);
    }
}
