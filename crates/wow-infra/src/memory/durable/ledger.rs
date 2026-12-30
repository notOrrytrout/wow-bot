//! Bounded typed death-risk events, not authoritative game state. A character
//! generation is a storage fence, independent of lane/session identifiers.
use super::{DurableMemory, MemoryNamespace};
use sha2::{Digest, Sha256};
use sqlx::{Connection as _, MySql, Transaction};
use std::{
    fmt,
    time::{Duration, SystemTime},
};
use tokio::sync::Mutex;
use wow_domain::{Vec3, WorldPosition};

pub const MAX_DEATH_RISKS: usize = 32;
pub const DEATH_RISK_FLOOR_YARDS: f32 = 8.;
const DEATH_RISK_RADIUS: f32 = 24.;
pub fn death_risk_area_matches(
    entry: u32,
    recorded: WorldPosition,
    candidate_entry: u32,
    candidate: WorldPosition,
) -> bool {
    entry == candidate_entry
        && recorded.map == candidate.map
        && candidate.point.is_finite()
        && (recorded.point.x - candidate.point.x).hypot(recorded.point.y - candidate.point.y)
            <= DEATH_RISK_RADIUS
        && (recorded.point.z - candidate.point.z).abs() <= DEATH_RISK_FLOOR_YARDS
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DeathRiskRecord {
    pub entry: u32,
    pub position: WorldPosition,
    pub observed_at_ms: u64,
    /// Retained only as legacy database schema metadata; never a freshness gate.
    pub expires_at_ms: u64,
}

pub fn wall_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

impl DeathRiskRecord {
    pub fn observed(entry: u32, position: WorldPosition, observed_at_ms: u64) -> Option<Self> {
        let record = Self {
            entry,
            position,
            observed_at_ms,
            expires_at_ms: observed_at_ms,
        };
        record.valid_at(observed_at_ms).then_some(record)
    }
    pub fn valid_at(self, now: u64) -> bool {
        self.entry != 0
            && self.position.point.is_finite()
            && self.position.orientation.is_finite()
            && self.observed_at_ms != 0
            && self.observed_at_ms <= now
    }
    fn event_key(self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"wow-death-risk-event-v1");
        hash.update(self.entry.to_be_bytes());
        hash.update(self.position.map.to_be_bytes());
        for value in [
            self.position.point.x,
            self.position.point.y,
            self.position.point.z,
            self.position.orientation,
        ] {
            hash.update(value.to_bits().to_be_bytes());
        }
        hash.update(self.observed_at_ms.to_be_bytes());
        hash.finalize().into()
    }
}

/// Older repeats cannot refresh newer evidence or move its area anchor.
fn merge_records(
    mut existing: Vec<DeathRiskRecord>,
    incoming: Vec<DeathRiskRecord>,
) -> Vec<DeathRiskRecord> {
    for mut record in incoming {
        if let Some(index) = existing.iter().position(|old| {
            death_risk_area_matches(old.entry, old.position, record.entry, record.position)
        }) {
            if existing[index].observed_at_ms >= record.observed_at_ms {
                continue;
            }
            record.position = existing.remove(index).position;
        }
        existing.push(record);
        existing.sort_by_key(|entry| entry.observed_at_ms);
        if existing.len() > MAX_DEATH_RISKS {
            existing.remove(0);
        }
    }
    existing
}

#[derive(Clone, Debug, PartialEq)]
pub struct LoadedDeathRisks {
    pub generation: u64,
    pub records: Vec<DeathRiskRecord>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteDeathRisks {
    Committed,
    StaleGeneration,
}

async fn generation(
    tx: &mut Transaction<'_, MySql>,
    namespace: MemoryNamespace,
    character: u64,
) -> Result<u64, String> {
    if character == 0 {
        return Err("durable memory character is not established".into());
    }
    sqlx::query("INSERT INTO wow_memory_scope (namespace,character_guid,generation) VALUES (?,?,0) ON DUPLICATE KEY UPDATE namespace=namespace")
        .bind(namespace.0.as_slice()).bind(character).execute(&mut **tx).await.map_err(|_| "could not establish scoped memory generation")?;
    sqlx::query_scalar(
        "SELECT generation FROM wow_memory_scope WHERE namespace=? AND character_guid=? FOR UPDATE",
    )
    .bind(namespace.0.as_slice())
    .bind(character)
    .fetch_one(&mut **tx)
    .await
    .map_err(|_| "could not lock scoped memory generation".into())
}

type DeathRiskRow = (u32, u32, f32, f32, f32, f32, u64, u64);

async fn load_records(
    tx: &mut Transaction<'_, MySql>,
    namespace: MemoryNamespace,
    character: u64,
    generation: u64,
    now: u64,
) -> Result<Vec<DeathRiskRecord>, String> {
    let rows: Vec<DeathRiskRow> = sqlx::query_as("SELECT entry_id,map_id,x,y,z,orientation,observed_at_ms,expires_at_ms FROM wow_memory_death_risk WHERE namespace=? AND character_guid=? AND generation=? ORDER BY observed_at_ms DESC,event_key LIMIT ?")
            .bind(namespace.0.as_slice()).bind(character).bind(generation).bind(MAX_DEATH_RISKS as u32).fetch_all(&mut **tx).await.map_err(|_| "could not load scoped death risks")?;
    let mut records = Vec::with_capacity(rows.len());
    for (entry, map, x, y, z, orientation, observed_at_ms, expires_at_ms) in rows.into_iter().rev()
    {
        let record = DeathRiskRecord {
            entry,
            position: WorldPosition {
                map,
                point: Vec3::new(x, y, z),
                orientation,
            },
            observed_at_ms,
            expires_at_ms,
        };
        if !record.valid_at(now) {
            return Err("stored death risk is invalid or has an uncertain clock".into());
        }
        records.push(record);
    }
    Ok(records)
}

const OP_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, PartialEq, Eq)]
pub enum MemoryOperationError {
    Deadline(&'static str),
    ConnectionUnavailable,
    Database(String),
}

impl fmt::Display for MemoryOperationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deadline(operation) => write!(
                f,
                "durable memory {operation} timed out; completion not confirmed"
            ),
            Self::ConnectionUnavailable => f.write_str("durable memory connection unavailable"),
            Self::Database(reason) => f.write_str(reason),
        }
    }
}

impl From<&str> for MemoryOperationError {
    fn from(reason: &str) -> Self {
        Self::Database(reason.to_owned())
    }
}

// Taking the connection before submitting SQL makes cancellation conservative:
// a timeout or owner cancellation drops that socket, including any pending
// transaction. Neither a dropped COMMIT reply nor a timeout proves rollback.
async fn bounded_operation<C, T>(
    slot: &Mutex<Option<C>>,
    limit: Duration,
    operation: &'static str,
    action: impl AsyncFnOnce(&mut C) -> Result<T, String>,
) -> Result<T, MemoryOperationError> {
    tokio::time::timeout(limit, async {
        let mut slot = slot.lock().await;
        let mut connection = slot
            .take()
            .ok_or(MemoryOperationError::ConnectionUnavailable)?;
        let outcome = action(&mut connection).await;
        *slot = Some(connection);
        outcome.map_err(MemoryOperationError::Database)
    })
    .await
    .map_err(|_| MemoryOperationError::Deadline(operation))?
}

impl DurableMemory {
    pub async fn load_death_risks(
        &self,
        namespace: MemoryNamespace,
        character: u64,
    ) -> Result<LoadedDeathRisks, MemoryOperationError> {
        bounded_operation(
            &self.connection,
            OP_TIMEOUT,
            "load",
            async move |connection| {
                let now = wall_time_ms();
                let mut tx = connection
                    .begin()
                    .await
                    .map_err(|_| "could not start durable memory load")?;
                let generation = generation(&mut tx, namespace, character).await?;
                let records = load_records(&mut tx, namespace, character, generation, now).await?;
                tx.commit()
                    .await
                    .map_err(|_| "could not commit durable memory load")?;
                Ok(LoadedDeathRisks {
                    generation,
                    records,
                })
            },
        )
        .await
    }
    pub async fn store_death_risks(
        &self,
        namespace: MemoryNamespace,
        character: u64,
        expected_generation: u64,
        records: Vec<DeathRiskRecord>,
    ) -> Result<WriteDeathRisks, MemoryOperationError> {
        bounded_operation(&self.connection, OP_TIMEOUT, "store", async move |connection| {
        let now = wall_time_ms();
        if records.len() > MAX_DEATH_RISKS || records.iter().any(|r| !r.valid_at(now)) {
            return Err("invalid durable death-risk write".into());
        }
        let mut tx = connection
            .begin()
            .await
            .map_err(|_| "could not start durable memory write")?;
        if generation(&mut tx, namespace, character).await? != expected_generation {
            return Ok(WriteDeathRisks::StaleGeneration);
        }
        let existing =
            load_records(&mut tx, namespace, character, expected_generation, now).await?;
        let records = merge_records(existing, records);
        // Replace only this locked character's bounded ledger. Reads and writes
        // serialize on the same generation row; retries coalesce by exact area
        // and unchanged observed time. No cross-character or legacy deletion.
        sqlx::query("DELETE FROM wow_memory_death_risk WHERE namespace=? AND character_guid=?")
            .bind(namespace.0.as_slice())
            .bind(character)
            .execute(&mut *tx)
            .await
            .map_err(|_| "could not replace scoped death-risk ledger")?;
        for r in records {
            let k = r.event_key();
            sqlx::query("INSERT INTO wow_memory_death_risk (namespace,character_guid,event_key,generation,entry_id,map_id,x,y,z,orientation,observed_at_ms,expires_at_ms) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)")
                .bind(namespace.0.as_slice()).bind(character).bind(k.as_slice()).bind(expected_generation).bind(r.entry).bind(r.position.map).bind(r.position.point.x).bind(r.position.point.y).bind(r.position.point.z).bind(r.position.orientation).bind(r.observed_at_ms).bind(r.expires_at_ms).execute(&mut *tx).await.map_err(|_| "could not store scoped death-risk evidence")?;
        }
        tx.commit()
            .await
            .map_err(|_| "durable memory write commit not confirmed")?;
        Ok(WriteDeathRisks::Committed)
        }).await
    }
    pub async fn forget_death_risks(
        &self,
        namespace: MemoryNamespace,
        character: u64,
    ) -> Result<u64, MemoryOperationError> {
        bounded_operation(
            &self.connection,
            OP_TIMEOUT,
            "forget",
            async move |connection| {
                let mut tx = connection
                    .begin()
                    .await
                    .map_err(|_| "could not start durable memory clear")?;
                let next = generation(&mut tx, namespace, character)
                    .await?
                    .checked_add(1)
                    .ok_or("durable memory generation exhausted")?;
                sqlx::query(
            "UPDATE wow_memory_scope SET generation=? WHERE namespace=? AND character_guid=?",
        )
        .bind(next)
        .bind(namespace.0.as_slice())
        .bind(character)
        .execute(&mut *tx)
        .await
        .map_err(|_| "could not fence cleared death risks")?;
                sqlx::query(
                    "DELETE FROM wow_memory_death_risk WHERE namespace=? AND character_guid=?",
                )
                .bind(namespace.0.as_slice())
                .bind(character)
                .execute(&mut *tx)
                .await
                .map_err(|_| "could not clear scoped death risks")?;
                tx.commit()
                    .await
                    .map_err(|_| "durable memory clear commit not confirmed")?;
                Ok(next)
            },
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn interrupted_write_is_unknown_and_not_replayed() {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let slot = Mutex::new(Some(()));
        let (started, observed) = tokio::sync::oneshot::channel();
        let attempted = bounded_operation(&slot, Duration::from_millis(10), "store", async |_| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            started.send(()).unwrap();
            std::future::pending::<Result<(), String>>().await
        });
        let (result, independent) = tokio::join!(attempted, observed);
        assert!(independent.is_ok());
        assert_eq!(result, Err(MemoryOperationError::Deadline("store")));
        assert_eq!(
            bounded_operation(&slot, OP_TIMEOUT, "store", async |_| {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })
            .await,
            Err(MemoryOperationError::ConnectionUnavailable)
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn death_risk_event_is_idempotent_and_remains_valid_after_old_expiry() {
        let now = 1000;
        let pos = WorldPosition {
            map: 1,
            point: Vec3::new(2., 3., 4.),
            orientation: 0.,
        };
        let event = DeathRiskRecord::observed(5, pos, now).unwrap();
        assert_eq!(event.event_key(), event.event_key());
        assert_ne!(
            event.event_key(),
            DeathRiskRecord::observed(5, pos, now + 1)
                .unwrap()
                .event_key()
        );
        assert!(event.valid_at(now + 299_999));
        assert!(event.valid_at(now + 300_000));
        assert!(event.valid_at(u64::MAX));
        assert!(!event.valid_at(now - 1));
        assert!(DeathRiskRecord::observed(0, pos, now).is_none());
        assert!(
            DeathRiskRecord {
                expires_at_ms: now + 300_001,
                ..event
            }
            .valid_at(now)
        );
    }
    #[test]
    fn coalescing_retains_anchor_newest_observation_and_bounded_distinct_areas() {
        let origin = WorldPosition {
            map: 1,
            point: Vec3::new(2., 3., 4.),
            orientation: 0.,
        };
        let first = DeathRiskRecord::observed(5, origin, 1000).unwrap();
        let moved = DeathRiskRecord::observed(
            5,
            WorldPosition {
                point: Vec3::new(3., 3., 4.),
                ..origin
            },
            1100,
        )
        .unwrap();
        let merged = merge_records(vec![first], vec![moved, first]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].position, origin);
        assert_eq!(merged[0].observed_at_ms, moved.observed_at_ms);
        let many = (1..=40)
            .map(|n| DeathRiskRecord::observed(100 + n, origin, 2000 + u64::from(n)).unwrap())
            .collect();
        assert_eq!(merge_records(merged, many).len(), MAX_DEATH_RISKS);
    }

    #[tokio::test]
    #[ignore = "requires explicitly authorized dedicated isolated scratch MySQL database with seeded memory markers"]
    async fn isolated_mysql_durable_memory_restart_generation_and_character_scope() {
        use crate::{
            config::app::{AccountConfig, MemoryConfig, UpstreamConfig},
            memory::durable::{MemoryStartup, establish},
        };
        use wow_domain::{AccountId, LaneId};
        let config = MemoryConfig {
            database_url_env: "WOW_TEST_DURABLE_MEMORY_URL".into(),
            required: true,
        };
        let options = crate::memory::mysql::connection_options(&config.database_url_env).unwrap();
        assert!(
            options
                .get_database()
                .is_some_and(|name| name.starts_with("wow_memory_test_") && name.len() > 16),
            "must be a dedicated scratch test schema, never actual production memory"
        );
        let account = AccountConfig {
            lane: LaneId(1),
            account: AccountId(1),
            account_name: "fixture".into(),
            bot_id: "fixture".into(),
            password: "synthetic".into(),
            character: "Fixture".into(),
            enabled: true,
        };
        let upstream = UpstreamConfig {
            realm_name: format!("test-{}-{}", std::process::id(), wall_time_ms()),
            ..Default::default()
        };
        let ns = MemoryNamespace::configured(&upstream, &account, "fixture");
        let other = MemoryNamespace::configured(&upstream, &account, "other");
        let MemoryStartup::Ready(a) = establish(&config).await.unwrap() else {
            panic!("required backend not ready")
        };
        let position = WorldPosition {
            map: 1,
            point: Vec3::new(2., 3., 4.),
            orientation: 0.,
        };
        let record = DeathRiskRecord::observed(42, position, wall_time_ms()).unwrap();
        let initial = a.load_death_risks(ns, 1).await.unwrap();
        assert!(initial.records.is_empty());
        let (x, y) = tokio::join!(
            a.store_death_risks(ns, 1, initial.generation, vec![record]),
            a.store_death_risks(ns, 1, initial.generation, vec![record])
        );
        assert_eq!(x.unwrap(), WriteDeathRisks::Committed);
        assert_eq!(y.unwrap(), WriteDeathRisks::Committed);
        let char2 = a.load_death_risks(ns, 2).await.unwrap();
        let other_initial = a.load_death_risks(other, 1).await.unwrap();
        assert!(char2.records.is_empty());
        assert!(other_initial.records.is_empty());
        assert_eq!(
            a.store_death_risks(ns, 2, char2.generation, vec![record])
                .await
                .unwrap(),
            WriteDeathRisks::Committed
        );
        drop(a);
        let MemoryStartup::Ready(b) = establish(&config).await.unwrap() else {
            panic!("restart backend not ready")
        };
        let reloaded = b.load_death_risks(ns, 1).await.unwrap();
        assert_eq!(reloaded.records, vec![record]);
        assert_eq!(
            b.forget_death_risks(ns, 1).await.unwrap(),
            initial.generation + 1
        );
        assert_eq!(
            b.store_death_risks(ns, 1, initial.generation, vec![record])
                .await
                .unwrap(),
            WriteDeathRisks::StaleGeneration
        );
        assert!(b.load_death_risks(ns, 1).await.unwrap().records.is_empty());
        assert_eq!(
            b.load_death_risks(ns, 2).await.unwrap().records,
            vec![record]
        );
        let now = wall_time_ms();
        let retained = DeathRiskRecord::observed(43, position, now - 300_000).unwrap();
        let generation = b.load_death_risks(ns, 1).await.unwrap().generation;
        assert_eq!(
            b.store_death_risks(ns, 1, generation, vec![retained])
                .await
                .unwrap(),
            WriteDeathRisks::Committed
        );
        assert_eq!(
            b.load_death_risks(ns, 1).await.unwrap().records,
            vec![retained]
        );
        assert!(
            b.load_death_risks(other, 1)
                .await
                .unwrap()
                .records
                .is_empty()
        );
    }
    #[tokio::test]
    #[ignore = "requires explicitly authorized dedicated isolated scratch DB; invoke separate write/read harness processes"]
    async fn isolated_mysql_two_process_restart() {
        use crate::{
            config::app::{AccountConfig, MemoryConfig, UpstreamConfig},
            memory::durable::{MemoryStartup, establish},
        };
        use wow_domain::{AccountId, LaneId};
        let config = MemoryConfig {
            database_url_env: "WOW_TEST_DURABLE_MEMORY_URL".into(),
            required: true,
        };
        let options = crate::memory::mysql::connection_options(&config.database_url_env).unwrap();
        assert!(
            options
                .get_database()
                .is_some_and(|name| name.starts_with("wow_memory_test_") && name.len() > 16),
            "isolated scratch schema required"
        );
        let run =
            std::env::var("WOW_TEST_DURABLE_MEMORY_RUN_ID").expect("unique synthetic test ID");
        assert!(
            !run.is_empty()
                && run.len() <= 64
                && run
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        let observed = std::env::var("WOW_TEST_DURABLE_MEMORY_OBSERVED_MS")
            .expect("same original timestamp for both phases")
            .parse::<u64>()
            .unwrap();
        let phase = std::env::var("WOW_TEST_DURABLE_MEMORY_PHASE").expect("write or read");
        assert!(matches!(phase.as_str(), "write" | "read"));
        let account = AccountConfig {
            lane: LaneId(1),
            account: AccountId(1),
            account_name: "two-process-fixture".into(),
            bot_id: "fixture".into(),
            password: "synthetic".into(),
            character: "Fixture".into(),
            enabled: true,
        };
        let upstream = UpstreamConfig {
            realm_name: format!("isolated-restart-{run}"),
            ..Default::default()
        };
        let namespace = MemoryNamespace::configured(&upstream, &account, "fixture");
        let expected = DeathRiskRecord::observed(
            524,
            WorldPosition {
                map: 1,
                point: Vec3::new(12., 34., 56.),
                orientation: 0.,
            },
            observed,
        )
        .unwrap();
        assert!(
            expected.valid_at(wall_time_ms()),
            "confirmed observation must not be from the future"
        );
        let MemoryStartup::Ready(backend) = establish(&config).await.unwrap() else {
            panic!("backend unavailable")
        };
        if phase == "write" {
            let original = backend.load_death_risks(namespace, 9).await.unwrap();
            assert!(original.records.is_empty());
            assert_eq!(original.generation, 0);
            assert_eq!(
                backend
                    .store_death_risks(namespace, 9, original.generation, vec![expected])
                    .await
                    .unwrap(),
                WriteDeathRisks::Committed
            );
            println!(
                "isolated write phase committed pid={} original_observed_ms={}",
                std::process::id(),
                expected.observed_at_ms
            );
        } else {
            let original = backend.load_death_risks(namespace, 9).await.unwrap();
            assert_eq!(original.generation, 0);
            assert_eq!(original.records, vec![expected]);
            println!(
                "isolated read phase confirmed original record pid={} original_observed_ms={}",
                std::process::id(),
                expected.observed_at_ms
            );
        }
    }
}
