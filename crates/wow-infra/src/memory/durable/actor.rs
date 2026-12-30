//! Serial per-worker memory I/O. A protected forget has queue priority.
//! In-flight operations remain correlated; gameplay never awaits their completion.
use super::{
    DeathRiskRecord, DurableMemory, LoadedDeathRisks, MemoryNamespace, MemoryOperationError,
    WriteDeathRisks, connect_verified, connection_parameters,
};
use crate::config::app::MemoryConfig;
use std::time::Duration;
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryBinding {
    pub token: u64,
    pub character: u64,
}
#[derive(Debug)]
pub enum MemoryWork {
    Load(MemoryBinding),
    Store {
        binding: MemoryBinding,
        generation: u64,
        records: Vec<DeathRiskRecord>,
    },
}
#[derive(Clone, Copy, Debug)]
pub struct MemoryForget {
    pub request: u64,
    pub character: u64,
}
#[derive(Debug)]
pub enum MemoryResult {
    Loaded {
        binding: MemoryBinding,
        result: Result<LoadedDeathRisks, MemoryOperationError>,
    },
    Stored {
        binding: MemoryBinding,
        result: Result<WriteDeathRisks, MemoryOperationError>,
    },
    Forgotten {
        request: MemoryForget,
        result: Result<u64, MemoryOperationError>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum MemoryBackendStatus {
    Pending,
    Ready,
    Unavailable(String),
}

pub struct MemoryClient {
    work: mpsc::Sender<MemoryWork>,
    forget: mpsc::Sender<MemoryForget>,
    result: mpsc::Receiver<MemoryResult>,
    task: Option<JoinHandle<()>>,
    status: watch::Receiver<MemoryBackendStatus>,
}
pub struct MemoryActorChannels {
    pub work: mpsc::Receiver<MemoryWork>,
    pub forget: mpsc::Receiver<MemoryForget>,
    pub result: mpsc::Sender<MemoryResult>,
}
impl MemoryClient {
    pub fn channel() -> (Self, MemoryActorChannels) {
        let (_, status) = watch::channel(MemoryBackendStatus::Ready);
        Self::channel_with_status(status)
    }
    fn channel_with_status(
        status: watch::Receiver<MemoryBackendStatus>,
    ) -> (Self, MemoryActorChannels) {
        let (work, w) = mpsc::channel(8);
        let (forget, f) = mpsc::channel(1);
        let (r, result) = mpsc::channel(16);
        (
            Self {
                work,
                forget,
                result,
                task: None,
                status,
            },
            MemoryActorChannels {
                work: w,
                forget: f,
                result: r,
            },
        )
    }
    /// Readiness is an explicit verification result, not elapsed time.
    pub fn backend_status(&self) -> MemoryBackendStatus {
        self.status.borrow().clone()
    }
    pub fn backend_status_receiver(&self) -> watch::Receiver<MemoryBackendStatus> {
        self.status.clone()
    }
    pub fn work_capacity(&self) -> usize {
        self.work.capacity()
    }
    pub fn forget_capacity(&self) -> usize {
        self.forget.capacity()
    }
    pub fn is_closed(&self) -> bool {
        self.work.is_closed() || self.forget.is_closed()
    }
    pub fn try_work(&self, work: MemoryWork) -> bool {
        self.work.try_send(work).is_ok()
    }
    pub fn try_forget(&self, forget: MemoryForget) -> bool {
        self.forget.try_send(forget).is_ok()
    }
    pub fn try_result(&mut self) -> Option<MemoryResult> {
        self.result.try_recv().ok()
    }
    pub async fn finish(self) {
        let Self {
            work,
            forget,
            result,
            task,
            status: _,
        } = self;
        drop(work);
        drop(forget);
        drop(result);
        if let Some(mut task) = task
            && tokio::time::timeout(Duration::from_secs(4), &mut task)
                .await
                .is_err()
        {
            task.abort();
            let _ = task.await;
            tracing::warn!(
                "durable memory shutdown grace exceeded; outstanding writes not confirmed"
            );
        }
    }
}
/// Validate configuration without any network I/O, then start connection/schema
/// verification on an independent task. Required mode rejects invalid local
/// configuration immediately; an unresponsive backend becomes Unavailable at its I/O deadline.
/// Neither state blocks unrelated work or authorizes required-memory gameplay.
pub fn prepare_actor(
    config: &MemoryConfig,
    namespace: MemoryNamespace,
) -> Result<Option<MemoryClient>, String> {
    let (options, database) = match connection_parameters(config) {
        Ok(parameters) => parameters,
        Err(reason) if config.required => {
            return Err(format!("required persistent memory unavailable: {reason}"));
        }
        Err(reason) => {
            tracing::warn!(%reason, "optional persistent memory unavailable");
            return Ok(None);
        }
    };
    let (status_tx, status) = watch::channel(MemoryBackendStatus::Pending);
    let (mut client, channels) = MemoryClient::channel_with_status(status);
    client.task = Some(tokio::spawn(async move {
        match connect_verified(options, database).await {
            Ok(backend) => {
                status_tx.send_replace(MemoryBackendStatus::Ready);
                tracing::info!("durable memory backend verification complete");
                backend.serve(namespace, channels, status_tx).await;
            }
            Err(reason) => {
                status_tx.send_replace(MemoryBackendStatus::Unavailable(reason.clone()));
                tracing::warn!(%reason, "durable memory backend verification failed");
                // Closing these channels is explicit evidence to the lane. No
                // connection retry or gameplay receipt is fabricated.
            }
        }
    }));
    Ok(Some(client))
}

impl DurableMemory {
    pub fn start_actor(self, namespace: MemoryNamespace) -> MemoryClient {
        let (status_tx, status) = watch::channel(MemoryBackendStatus::Ready);
        let (mut client, channels) = MemoryClient::channel_with_status(status);
        client.task = Some(tokio::spawn(self.serve(namespace, channels, status_tx)));
        client
    }

    async fn serve(
        self,
        namespace: MemoryNamespace,
        channels: MemoryActorChannels,
        status: watch::Sender<MemoryBackendStatus>,
    ) {
        let MemoryActorChannels {
            mut work,
            mut forget,
            result,
        } = channels;
        let mut ordinary_open = true;
        let mut forget_open = true;
        while ordinary_open || forget_open {
            let outcome = tokio::select! { biased;
                next=forget.recv(),if forget_open=>match next {Some(request)=>MemoryResult::Forgotten{request,result:self.forget_death_risks(namespace,request.character).await},None=>{forget_open=false;continue;}},
                next=work.recv(),if ordinary_open=>match next {Some(MemoryWork::Load(binding))=>MemoryResult::Loaded{binding,result:self.load_death_risks(namespace,binding.character).await},Some(MemoryWork::Store{binding,generation,records})=>MemoryResult::Stored{binding,result:self.store_death_risks(namespace,binding.character,generation,records).await},None=>{ordinary_open=false;continue;}}
            };
            if result.try_send(outcome).is_err() {
                tracing::warn!(
                    "durable memory result queue unavailable; completion not confirmed to lane"
                );
            }
            if self.connection.lock().await.is_none() {
                status.send_replace(MemoryBackendStatus::Unavailable(
                    "durable memory connection discarded after interrupted operation".into(),
                ));
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::app::{AccountConfig, UpstreamConfig};
    use wow_domain::{AccountId, LaneId};

    #[tokio::test]
    async fn worker_shutdown_allows_a_pending_request_to_finish() {
        let (mut client, mut channels) = MemoryClient::channel();
        let (completed_tx, completed_rx) = tokio::sync::oneshot::channel();
        client.task = Some(tokio::spawn(async move {
            assert!(channels.work.recv().await.is_none());
            tokio::task::yield_now().await;
            completed_tx.send(()).unwrap();
        }));
        client.finish().await;
        completed_rx.await.unwrap();
    }

    #[test]
    fn backend_status_follows_explicit_evidence_and_queue_changes() {
        let (status_tx, status) = watch::channel(MemoryBackendStatus::Pending);
        let (client, channels) = MemoryClient::channel_with_status(status);
        let receiver = client.backend_status_receiver();
        assert_eq!(client.backend_status(), MemoryBackendStatus::Pending);
        assert_eq!(*receiver.borrow(), MemoryBackendStatus::Pending);
        assert_eq!(client.work_capacity(), 8);
        status_tx.send_replace(MemoryBackendStatus::Ready);
        assert_eq!(client.backend_status(), MemoryBackendStatus::Ready);
        assert!(client.try_work(MemoryWork::Load(MemoryBinding {
            token: 1,
            character: 1
        })));
        assert_eq!(client.work_capacity(), 7);
        drop(channels);
        status_tx.send_replace(MemoryBackendStatus::Unavailable("connection closed".into()));
        assert!(client.is_closed());
        assert_eq!(
            client.backend_status(),
            MemoryBackendStatus::Unavailable("connection closed".into())
        );
    }

    #[test]
    fn invalid_local_configuration_is_not_a_pending_connection() {
        let mut config = MemoryConfig {
            database_url_env: "WOW_DURABLE_TEST_ABSENT_627194".into(),
            required: true,
        };
        let account = AccountConfig {
            lane: LaneId(1),
            account: AccountId(1),
            account_name: "fixture".into(),
            bot_id: "fixture".into(),
            password: "fixture".into(),
            character: "Fixture".into(),
            enabled: true,
        };
        let namespace =
            MemoryNamespace::configured(&UpstreamConfig::default(), &account, "fixture");
        assert!(prepare_actor(&config, namespace).is_err());
        config.required = false;
        assert!(prepare_actor(&config, namespace).unwrap().is_none());
    }
}
