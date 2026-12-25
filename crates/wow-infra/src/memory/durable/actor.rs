//! Serial per-worker memory I/O. The separate priority clear channel means a
//! protected forget waits behind at most the current bounded operation.
use super::{DeathRiskRecord, DurableMemory, LoadedDeathRisks, MemoryNamespace, WriteDeathRisks};
use std::time::Duration;
use tokio::{sync::mpsc, task::JoinHandle};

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
        result: Result<LoadedDeathRisks, String>,
    },
    Stored {
        binding: MemoryBinding,
        result: Result<WriteDeathRisks, String>,
    },
    Forgotten {
        request: MemoryForget,
        result: Result<u64, String>,
    },
}

pub struct MemoryClient {
    work: mpsc::Sender<MemoryWork>,
    forget: mpsc::Sender<MemoryForget>,
    result: mpsc::Receiver<MemoryResult>,
    task: Option<JoinHandle<()>>,
}
pub struct MemoryActorChannels {
    pub work: mpsc::Receiver<MemoryWork>,
    pub forget: mpsc::Receiver<MemoryForget>,
    pub result: mpsc::Sender<MemoryResult>,
}
impl MemoryClient {
    pub fn channel() -> (Self, MemoryActorChannels) {
        let (work, w) = mpsc::channel(8);
        let (forget, f) = mpsc::channel(1);
        let (r, result) = mpsc::channel(16);
        (
            Self {
                work,
                forget,
                result,
                task: None,
            },
            MemoryActorChannels {
                work: w,
                forget: f,
                result: r,
            },
        )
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
            mut task,
        } = self;
        drop(work);
        drop(forget);
        drop(result);
        if let Some(task) = task.as_mut()
            && tokio::time::timeout(Duration::from_secs(4), &mut *task)
                .await
                .is_err()
        {
            task.abort();
            tracing::warn!(
                "durable memory shutdown flush deadline exceeded; outstanding writes not confirmed"
            );
        }
    }
}
impl DurableMemory {
    pub fn start_actor(self, namespace: MemoryNamespace) -> MemoryClient {
        let (mut client, channels) = MemoryClient::channel();
        client.task = Some(tokio::spawn(async move {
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
            }
        }));
        client
    }
}
