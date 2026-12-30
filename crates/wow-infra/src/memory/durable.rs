//! Dedicated, versioned durable advisory memory. A backend is ready only after
//! a secure connection, exact owned schema checks and a rollback-only
//! read/write probe. This does not make locally predicted state authoritative.
use crate::config::app::{AccountConfig, MemoryConfig, UpstreamConfig};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{
    Column as _, Connection as _, MySqlConnection, Row, TypeInfo as _, mysql::MySqlConnectOptions,
};
use std::time::{Duration, SystemTime};
use tokio::sync::Mutex;
mod actor;
mod ledger;
pub use actor::*;
pub use ledger::*;

const SCHEMA_VERSION: u32 = 1;
const SCHEMA_TABLE: &str = "wow_memory_schema";
const SCOPE_TABLE: &str = "wow_memory_scope";
const RISK_TABLE: &str = "wow_memory_death_risk";
const SCHEMA_DDL: &str = "CREATE TABLE IF NOT EXISTS wow_memory_schema (singleton TINYINT UNSIGNED NOT NULL PRIMARY KEY, version INT UNSIGNED NOT NULL) ENGINE=InnoDB";
const SCOPE_DDL: &str = "CREATE TABLE IF NOT EXISTS wow_memory_scope (namespace BINARY(32) NOT NULL, character_guid BIGINT UNSIGNED NOT NULL, generation BIGINT UNSIGNED NOT NULL, PRIMARY KEY (namespace, character_guid)) ENGINE=InnoDB";
const RISK_DDL: &str = "CREATE TABLE IF NOT EXISTS wow_memory_death_risk (namespace BINARY(32) NOT NULL, character_guid BIGINT UNSIGNED NOT NULL, event_key BINARY(32) NOT NULL, generation BIGINT UNSIGNED NOT NULL, entry_id INT UNSIGNED NOT NULL, map_id INT UNSIGNED NOT NULL, x FLOAT NOT NULL, y FLOAT NOT NULL, z FLOAT NOT NULL, orientation FLOAT NOT NULL, observed_at_ms BIGINT UNSIGNED NOT NULL, expires_at_ms BIGINT UNSIGNED NOT NULL, PRIMARY KEY (namespace, character_guid, event_key)) ENGINE=InnoDB";

/// Lane and process identifiers are intentionally excluded. A server or account
/// change creates a different scope; actual server character GUID is a separate
/// key. Only the digest, never account credentials, crosses worker startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MemoryNamespace([u8; 32]);

impl MemoryNamespace {
    pub fn configured(upstream: &UpstreamConfig, account: &AccountConfig, bot_id: &str) -> Self {
        let mut hash = Sha256::new();
        for part in [
            "wow-memory-namespace-v1".to_owned(),
            upstream.auth_host.trim().to_ascii_lowercase(),
            upstream.auth_port.to_string(),
            upstream.world_host.trim().to_ascii_lowercase(),
            upstream.world_port.to_string(),
            upstream.realm_name.clone(),
            account.account.get().to_string(),
            account.account_name.to_ascii_uppercase(),
            bot_id.to_owned(),
        ] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        Self(hash.finalize().into())
    }

    fn probe() -> Self {
        let mut hash = Sha256::new();
        hash.update(b"wow-memory-rollback-only-probe-v1");
        hash.update(std::process::id().to_be_bytes());
        hash.update(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
                .to_be_bytes(),
        );
        Self(hash.finalize().into())
    }
}

/// Non-secret worker startup arguments. The URL is resolved only from the
/// inherited environment; no credential is serialized on the command line.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerMemoryConfig {
    pub config: MemoryConfig,
    pub namespace: MemoryNamespace,
}

pub struct DurableMemory {
    // Keep one verified connection; never automatically reconnect or replay a write.
    // The worker uses a separate asynchronous actor; lane ticks never wait for this lock.
    connection: Mutex<Option<MySqlConnection>>,
}

pub enum MemoryStartup {
    Ready(DurableMemory),
    Unavailable(String),
}

/// Required configuration is a hard runtime startup gate. Optional mode
/// explicitly reports why durable storage is unavailable instead of faking it.
pub async fn establish(config: &MemoryConfig) -> Result<MemoryStartup, String> {
    let result = connect_and_verify(config).await;
    match result {
        Ok(memory) => Ok(MemoryStartup::Ready(memory)),
        Err(reason) if config.required => {
            Err(format!("required persistent memory unavailable: {reason}"))
        }
        Err(reason) => Ok(MemoryStartup::Unavailable(reason)),
    }
}

fn connection_parameters(config: &MemoryConfig) -> Result<(MySqlConnectOptions, String), String> {
    let options = super::mysql::connection_options(&config.database_url_env)?;
    let database = options
        .get_database()
        .filter(|name| !name.trim().is_empty())
        .ok_or("persistent memory URL must select a dedicated database")?
        .to_owned();
    Ok((options, database))
}

async fn connect_and_verify(config: &MemoryConfig) -> Result<DurableMemory, String> {
    let (options, database) = connection_parameters(config)?;
    connect_verified(options, database).await
}

async fn connect_verified(
    options: MySqlConnectOptions,
    database: String,
) -> Result<DurableMemory, String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut connection =
            super::mysql::connect_with_deadline(&options, Duration::from_secs(3)).await?;
        let legacy_identity = verify_database(&mut connection, &database).await?;
        verify_or_create_schema(&mut connection, legacy_identity).await?;
        verify_transaction(&mut connection).await?;
        Ok(DurableMemory {
            connection: Mutex::new(Some(connection)),
        })
    })
    .await
    .map_err(|_| {
        "persistent memory startup timed out; schema verification not confirmed".to_owned()
    })?
}

fn dedicated_database(database: &str, tables: &[String]) -> bool {
    if ["mysql", "information_schema", "performance_schema", "sys"]
        .iter()
        .any(|name| database.eq_ignore_ascii_case(name))
    {
        return false;
    }
    // An arbitrary (even empty) database is not evidence of dedicated memory.
    // The legacy deployment has explicit markers; a new-only deployment must
    // have the owned schema marker and its verified version before DDL.
    let known_tables_only = tables.iter().all(|name| {
        matches!(
            name.as_str(),
            SCHEMA_TABLE
                | SCOPE_TABLE
                | RISK_TABLE
                | "bot_goals"
                | "recent_group_members"
                | "shared_group_experiences"
        ) || super::mysql::BOT_MEMORY_TABLES.contains(&name.as_str())
    });
    known_tables_only && (legacy_identity(tables) || tables.iter().any(|name| name == SCHEMA_TABLE))
}

fn legacy_identity(tables: &[String]) -> bool {
    ["planner_state", "memory_facts", "mob_death_risks"]
        .iter()
        .all(|required| tables.iter().any(|table| table == required))
}

// information_schema can expose valid text through a BLOB/binary wire
// type (MySQL 8.4 DATA_TYPE does). Decode its exact bytes as UTF-8 without
// lossy replacement, truncation, trimming or weakening schema comparisons.
fn metadata_text(bytes: Vec<u8>) -> Result<String, std::string::FromUtf8Error> {
    String::from_utf8(bytes)
}

async fn verify_database(connection: &mut MySqlConnection, expected: &str) -> Result<bool, String> {
    let selected: Option<Vec<u8>> = sqlx::query_scalar("SELECT DATABASE()")
        .fetch_one(&mut *connection)
        .await
        .map_err(|_| "could not verify selected persistent memory database")?;
    let selected = selected
        .map(metadata_text)
        .transpose()
        .map_err(|_| "selected persistent memory database metadata is not UTF-8")?;
    if selected.as_deref() != Some(expected) {
        return Err("persistent memory selected database does not match configuration".into());
    }
    let tables: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT TABLE_NAME FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE()",
    )
    .fetch_all(&mut *connection)
    .await
    .map_err(|_| "could not inspect dedicated memory database identity")?;
    let tables = tables
        .into_iter()
        .map(metadata_text)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| "dedicated memory table-name metadata is not UTF-8")?;
    if !dedicated_database(expected, &tables) {
        return Err("configured database is not a recognized dedicated memory database".into());
    }
    Ok(legacy_identity(&tables))
}

// Schema shape is explicit and portable across MySQL/MariaDB integer display
// widths. Refuse mismatched/future tables instead of overwriting or altering.
#[derive(Clone, Copy)]
struct Column {
    name: &'static str,
    kind: &'static str,
    unsigned: bool,
    bytes: Option<u64>,
}
const fn col(name: &'static str, kind: &'static str, unsigned: bool) -> Column {
    Column {
        name,
        kind,
        unsigned,
        bytes: None,
    }
}
const fn digest(name: &'static str) -> Column {
    Column {
        name,
        kind: "binary",
        unsigned: false,
        bytes: Some(32),
    }
}
const SCHEMA_COLUMNS: &[Column] = &[
    col("singleton", "tinyint", true),
    col("version", "int", true),
];
const SCOPE_COLUMNS: &[Column] = &[
    digest("namespace"),
    col("character_guid", "bigint", true),
    col("generation", "bigint", true),
];
const RISK_COLUMNS: &[Column] = &[
    digest("namespace"),
    col("character_guid", "bigint", true),
    digest("event_key"),
    col("generation", "bigint", true),
    col("entry_id", "int", true),
    col("map_id", "int", true),
    col("x", "float", false),
    col("y", "float", false),
    col("z", "float", false),
    col("orientation", "float", false),
    col("observed_at_ms", "bigint", true),
    col("expires_at_ms", "bigint", true),
];
struct SchemaTable {
    name: &'static str,
    ddl: &'static str,
    columns: &'static [Column],
    primary: &'static [&'static str],
}
const TABLES: &[SchemaTable] = &[
    SchemaTable {
        name: SCHEMA_TABLE,
        ddl: SCHEMA_DDL,
        columns: SCHEMA_COLUMNS,
        primary: &["singleton"],
    },
    SchemaTable {
        name: SCOPE_TABLE,
        ddl: SCOPE_DDL,
        columns: SCOPE_COLUMNS,
        primary: &["namespace", "character_guid"],
    },
    SchemaTable {
        name: RISK_TABLE,
        ddl: RISK_DDL,
        columns: RISK_COLUMNS,
        primary: &["namespace", "character_guid", "event_key"],
    },
];

async fn table_exists(
    connection: &mut MySqlConnection,
    table: &SchemaTable,
) -> Result<bool, String> {
    let engine: Option<Option<Vec<u8>>> = sqlx::query_scalar("SELECT ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=?")
        .bind(table.name).fetch_optional(&mut *connection).await.map_err(|_| "could not inspect durable memory table")?;
    match engine {
        None => Ok(false),
        Some(Some(engine)) => {
            let engine = metadata_text(engine).map_err(|_| {
                format!(
                    "durable memory table {} engine metadata is not UTF-8",
                    table.name
                )
            })?;
            if engine.eq_ignore_ascii_case("InnoDB") {
                Ok(true)
            } else {
                Err(format!(
                    "durable memory table {} must use InnoDB",
                    table.name
                ))
            }
        }
        Some(None) => Err(format!(
            "durable memory table {} must use InnoDB",
            table.name
        )),
    }
}

fn checked_metadata_length(length: Option<i64>) -> Result<Option<u64>, std::num::TryFromIntError> {
    length.map(u64::try_from).transpose()
}

async fn verify_shape(connection: &mut MySqlConnection, table: &SchemaTable) -> Result<(), String> {
    if !table_exists(connection, table).await? {
        return Err(format!("durable memory table {} is missing", table.name));
    }
    // MySQL 8.4 exposes CHARACTER_MAXIMUM_LENGTH as nullable *signed*
    // BIGINT. SQLx correctly rejects decoding its non-null values as u64.
    // Normalize that metadata to signed and check the conversion, preserving
    // the exact binary length comparison on both MySQL and MariaDB.
    let rows = sqlx::query("SELECT COLUMN_NAME, DATA_TYPE, COLUMN_TYPE, IS_NULLABLE, CAST(CHARACTER_MAXIMUM_LENGTH AS SIGNED) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? ORDER BY ORDINAL_POSITION")
        .bind(table.name).fetch_all(&mut *connection).await.map_err(|_| format!("could not inspect durable memory columns of {}", table.name))?;
    if rows.len() != table.columns.len() {
        return Err(format!(
            "durable memory table {} column count mismatch: expected {}, found {}",
            table.name,
            table.columns.len(),
            rows.len()
        ));
    }
    for (row, column) in rows.iter().zip(table.columns) {
        let decode_error = |index: usize, field: &str| {
            format!(
                "durable memory table {} column {} metadata decode failed: {} (wire type {})",
                table.name,
                column.name,
                field,
                row.column(index).type_info().name()
            )
        };
        let mismatch = |field: &str| {
            format!(
                "durable memory table {} column {} schema mismatch: {}",
                table.name, column.name, field
            )
        };
        let read_text = |index: usize, field: &str| -> Result<String, String> {
            let bytes: Vec<u8> = row.try_get(index).map_err(|_| decode_error(index, field))?;
            metadata_text(bytes).map_err(|_| {
                format!(
                    "durable memory table {} column {} metadata is not UTF-8: {}",
                    table.name, column.name, field
                )
            })
        };
        let name = read_text(0, "column name")?;
        let kind = read_text(1, "data type")?;
        let ty = read_text(2, "column type")?;
        let nullable = read_text(3, "nullability")?;
        let signed_length: Option<i64> = row
            .try_get(4)
            .map_err(|_| decode_error(4, "maximum length"))?;
        let length = checked_metadata_length(signed_length)
            .map_err(|_| mismatch("negative maximum length"))?;
        if name != column.name {
            return Err(mismatch("name or ordinal"));
        }
        if kind != column.kind {
            return Err(mismatch("data type"));
        }
        if ty.contains("unsigned") != column.unsigned {
            return Err(mismatch("integer signedness"));
        }
        if nullable != "NO" {
            return Err(mismatch("nullability"));
        }
        if length != column.bytes {
            return Err(format!(
                "{} (expected {:?}, found {:?})",
                mismatch("maximum length"),
                column.bytes,
                length
            ));
        }
    }
    let primary: Vec<Vec<u8>> = sqlx::query_scalar("SELECT COLUMN_NAME FROM information_schema.KEY_COLUMN_USAGE WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME=? AND CONSTRAINT_NAME='PRIMARY' ORDER BY ORDINAL_POSITION")
        .bind(table.name).fetch_all(&mut *connection).await.map_err(|_| format!("could not inspect durable memory primary key of {}", table.name))?;
    let primary = primary
        .into_iter()
        .map(metadata_text)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            format!(
                "durable memory table {} primary-key metadata is not UTF-8",
                table.name
            )
        })?;
    if primary != table.primary {
        return Err(format!(
            "durable memory table {} primary key mismatch",
            table.name
        ));
    }
    Ok(())
}

async fn verify_version(connection: &mut MySqlConnection, allow_empty: bool) -> Result<(), String> {
    let rows: Vec<(u8, u32)> = sqlx::query_as("SELECT singleton, version FROM wow_memory_schema")
        .fetch_all(&mut *connection)
        .await
        .map_err(|_| "could not read durable memory schema version")?;
    if (allow_empty && rows.is_empty()) || rows == [(1, SCHEMA_VERSION)] {
        Ok(())
    } else {
        Err("unsupported durable memory schema version".into())
    }
}

async fn verify_or_create_schema(
    connection: &mut MySqlConnection,
    legacy_identity: bool,
) -> Result<(), String> {
    // Inspect pre-existing owned names and version before any additive DDL.
    for table in TABLES {
        if table_exists(connection, table).await? {
            verify_shape(connection, table).await?;
            if table.name == SCHEMA_TABLE {
                verify_version(connection, legacy_identity).await?;
            }
        }
    }
    for table in TABLES {
        if !table_exists(connection, table).await? {
            sqlx::query(table.ddl)
                .execute(&mut *connection)
                .await
                .map_err(|_| "could not establish durable memory schema")?;
        }
        verify_shape(connection, table).await?;
    }
    verify_version(connection, true).await?;
    // Idempotent initialization; never overwrite an existing version.
    sqlx::query("INSERT INTO wow_memory_schema (singleton,version) VALUES (1,?) ON DUPLICATE KEY UPDATE singleton=singleton")
        .bind(SCHEMA_VERSION).execute(&mut *connection).await.map_err(|_| "could not initialize durable memory schema version")?;
    verify_version(connection, false).await
}

async fn verify_transaction(connection: &mut MySqlConnection) -> Result<(), String> {
    let key = MemoryNamespace::probe();
    let mut tx = connection
        .begin()
        .await
        .map_err(|_| "could not start durable memory readiness transaction")?;
    // Unique probe identity; INSERT (not upsert) can never overwrite user data.
    sqlx::query(
        "INSERT INTO wow_memory_scope (namespace,character_guid,generation) VALUES (?,1,0)",
    )
    .bind(key.0.as_slice())
    .execute(&mut *tx)
    .await
    .map_err(|_| "durable memory scope write probe failed")?;
    let generation: u64 = sqlx::query_scalar(
        "SELECT generation FROM wow_memory_scope WHERE namespace=? AND character_guid=1 FOR UPDATE",
    )
    .bind(key.0.as_slice())
    .fetch_one(&mut *tx)
    .await
    .map_err(|_| "durable memory scope read probe failed")?;
    if generation != 0 {
        return Err("durable memory scope probe value mismatch".into());
    }
    sqlx::query("INSERT INTO wow_memory_death_risk (namespace,character_guid,event_key,generation,entry_id,map_id,x,y,z,orientation,observed_at_ms,expires_at_ms) VALUES (?,1,?,0,1,0,0,0,0,0,1,2)")
        .bind(key.0.as_slice()).bind(key.0.as_slice()).execute(&mut *tx).await.map_err(|_| "durable memory risk write probe failed")?;
    let expiry: u64 = sqlx::query_scalar("SELECT expires_at_ms FROM wow_memory_death_risk WHERE namespace=? AND character_guid=1 AND event_key=?")
        .bind(key.0.as_slice()).bind(key.0.as_slice()).fetch_one(&mut *tx).await.map_err(|_| "durable memory risk read probe failed")?;
    if expiry != 2 {
        return Err("durable memory risk probe value mismatch".into());
    }
    sqlx::query(
        "DELETE FROM wow_memory_death_risk WHERE namespace=? AND character_guid=1 AND event_key=?",
    )
    .bind(key.0.as_slice())
    .bind(key.0.as_slice())
    .execute(&mut *tx)
    .await
    .map_err(|_| "durable memory risk delete probe failed")?;
    sqlx::query("UPDATE wow_memory_scope SET generation=1 WHERE namespace=? AND character_guid=1")
        .bind(key.0.as_slice())
        .execute(&mut *tx)
        .await
        .map_err(|_| "durable memory generation update probe failed")?;
    tx.rollback()
        .await
        .map_err(|_| "durable memory readiness rollback failed")?;
    let remaining: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM wow_memory_scope WHERE namespace=?")
            .bind(key.0.as_slice())
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| "could not verify memory probe rollback")?;
    let risks: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM wow_memory_death_risk WHERE namespace=?")
            .bind(key.0.as_slice())
            .fetch_one(&mut *connection)
            .await
            .map_err(|_| "could not verify risk probe rollback")?;
    if remaining != 0 || risks != 0 {
        return Err("durable memory probe rollback was not confirmed".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{AccountId, LaneId};
    #[test]
    fn configured_namespace_is_stable_across_lane_and_isolated_by_realm_account_bot() {
        let mut upstream = UpstreamConfig::default();
        let mut account = AccountConfig {
            lane: LaneId(1),
            account: AccountId(1),
            account_name: "fixture".into(),
            bot_id: "bot".into(),
            password: "not-a-real-secret".into(),
            character: "first".into(),
            enabled: true,
        };
        let baseline = MemoryNamespace::configured(&upstream, &account, "bot");
        account.lane = LaneId(2);
        account.character = "other".into();
        account.password = "changed".into();
        assert_eq!(
            baseline,
            MemoryNamespace::configured(&upstream, &account, "bot")
        );
        assert_ne!(
            baseline,
            MemoryNamespace::configured(&upstream, &account, "other-bot")
        );
        account.account = AccountId(2);
        assert_ne!(
            baseline,
            MemoryNamespace::configured(&upstream, &account, "bot")
        );
        account.account = AccountId(1);
        upstream.realm_name = "other-realm".into();
        assert_ne!(
            baseline,
            MemoryNamespace::configured(&upstream, &account, "bot")
        );
    }
    #[test]
    fn metadata_text_decodes_exact_bytes_and_rejects_invalid_utf8() {
        assert_eq!(
            metadata_text(b"tinyint unsigned".to_vec()).unwrap(),
            "tinyint unsigned"
        );
        assert_eq!(
            metadata_text(b"binary(32) ".to_vec()).unwrap(),
            "binary(32) "
        );
        assert!(metadata_text(vec![0xff, 0xfe]).is_err());
    }

    #[test]
    fn signed_metadata_length_preserves_null_and_exact_nonnegative_length() {
        assert_eq!(checked_metadata_length(None).unwrap(), None);
        assert_eq!(checked_metadata_length(Some(32)).unwrap(), Some(32));
        assert_eq!(checked_metadata_length(Some(0)).unwrap(), Some(0));
        assert!(checked_metadata_length(Some(-1)).is_err());
    }
    #[test]
    fn dedicated_database_rejects_unrecognized_and_system_schemas() {
        assert!(!dedicated_database("mysql", &[]));
        assert!(!dedicated_database(
            "world",
            &["creature_template".to_owned()]
        ));
        assert!(!dedicated_database("fixture", &[]));
        assert!(!dedicated_database("fixture", &[SCOPE_TABLE.to_owned()]));
        assert!(!dedicated_database(
            "fixture",
            &[SCHEMA_TABLE.to_owned(), "creature_template".into()]
        ));
        assert!(!dedicated_database(
            "fixture",
            &[
                "planner_state".into(),
                "memory_facts".into(),
                "mob_death_risks".into(),
                "creature_template".into()
            ]
        ));
        assert!(dedicated_database(
            "fixture",
            &[SCHEMA_TABLE.to_owned(), SCOPE_TABLE.to_owned()]
        ));
        assert!(dedicated_database(
            "fixture",
            ["planner_state", "memory_facts", "mob_death_risks"]
                .map(str::to_owned)
                .as_slice()
        ));
    }
    #[tokio::test]
    async fn required_startup_fails_closed_optional_reports_degraded_without_env() {
        let mut config = MemoryConfig {
            database_url_env: "WOW_DURABLE_MEMORY_TEST_ABSENT_894121".into(),
            required: true,
        };
        assert!(
            establish(&config)
                .await
                .err()
                .unwrap()
                .contains("required persistent memory unavailable")
        );
        config.required = false;
        assert!(matches!(
            establish(&config).await.unwrap(),
            MemoryStartup::Unavailable(_)
        ));
    }
}
