use std::{env, str::FromStr, time::Duration};

use sqlx::{
    Connection as _, MySqlConnection,
    mysql::{MySqlConnectOptions, MySqlSslMode},
};

pub(super) const BOT_MEMORY_TABLES: &[&str] = &[
    "planner_state",
    "agreed_player_plans",
    "conversation_messages",
    "action_runs",
    "memory_facts",
    "spell_usage",
    "action_failures",
    "tool_usage",
    "learned_facts",
    "learned_fact_events",
    "mob_death_risks",
];

pub async fn clear_bot_memory(database_url_env: &str, bot_id: &str) -> Result<(), String> {
    let bot_id = bot_id.trim();
    if bot_id.is_empty() {
        return Err("cannot clear persistent memory without a configured bot identity".into());
    }
    let options = connection_options(database_url_env)?;
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut connection = connect_with_deadline(&options, Duration::from_secs(5)).await?;
        clear_bot_memory_with_connection(&mut connection, bot_id).await
    })
    .await
    .map_err(|_| "persistent memory clear timed out; commit not confirmed".to_owned())?
}

pub(super) async fn connect_with_deadline(
    options: &MySqlConnectOptions,
    limit: Duration,
) -> Result<MySqlConnection, String> {
    tokio::time::timeout(limit, MySqlConnection::connect_with(options))
        .await
        .map_err(|_| "persistent memory database connection timed out".to_owned())?
        .map_err(|_| "persistent memory database connection failed".to_owned())
}

/// Shared credential resolution and transport policy. Never return the URL or
/// driver's potentially credential-bearing connection error to a caller.
pub(super) fn connection_options(database_url_env: &str) -> Result<MySqlConnectOptions, String> {
    let database_url = env::var(database_url_env).ok();
    let database_url = configured_database_url(database_url_env, database_url.as_deref())?;
    let options = MySqlConnectOptions::from_str(database_url)
        .map_err(|_| "persistent memory database URL is invalid".to_owned())?;
    validate_connection_security(&options)?;
    Ok(options)
}

fn validate_connection_security(options: &MySqlConnectOptions) -> Result<(), String> {
    let verified_tls = matches!(options.get_ssl_mode(), MySqlSslMode::VerifyIdentity);
    crate::memory::remote::validate_remote_endpoint(
        options.get_host(),
        verified_tls,
        verified_tls,
        &crate::memory::remote::RemoteMemoryPolicy::default(),
    )
}

fn configured_database_url<'a>(env_name: &str, value: Option<&'a str>) -> Result<&'a str, String> {
    let value = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            format!("persistent memory is unavailable: environment variable {env_name} is not set")
        })?;
    Ok(value)
}

async fn clear_bot_memory_with_connection(
    connection: &mut MySqlConnection,
    bot_id: &str,
) -> Result<(), String> {
    let mut transaction = connection
        .begin()
        .await
        .map_err(|_| "could not start the persistent memory clear transaction".to_owned())?;
    for table in BOT_MEMORY_TABLES {
        let statement = delete_statement(table);
        sqlx::query(&statement)
            .bind(bot_id)
            .execute(&mut *transaction)
            .await
            .map_err(|_| format!("could not clear persistent memory table {table}"))?;
    }
    transaction
        .commit()
        .await
        .map_err(|_| "could not commit the persistent memory clear transaction".to_owned())
}

fn delete_statement(table: &str) -> String {
    format!("DELETE FROM {table} WHERE bot_id = ?")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_database_environment_variable_fails_closed_without_connecting() {
        let error = configured_database_url("TEST_TENTACLI_MEMORY_URL", None).unwrap_err();
        assert!(error.contains("TEST_TENTACLI_MEMORY_URL"));
        assert!(error.contains("not set"));
    }

    #[test]
    fn empty_database_environment_value_fails_closed_without_connecting() {
        assert!(configured_database_url("TEST_URL", Some("  ")).is_err());
    }

    #[test]
    fn clear_uses_only_static_tables_and_bot_bound_parameters() {
        assert_eq!(
            BOT_MEMORY_TABLES,
            &[
                "planner_state",
                "agreed_player_plans",
                "conversation_messages",
                "action_runs",
                "memory_facts",
                "spell_usage",
                "action_failures",
                "tool_usage",
                "learned_facts",
                "learned_fact_events",
                "mob_death_risks",
            ]
        );
        assert!(BOT_MEMORY_TABLES.iter().all(|table| {
            table
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
                && delete_statement(table) == format!("DELETE FROM {table} WHERE bot_id = ?")
        }));
        assert_eq!(
            delete_statement("planner_state"),
            "DELETE FROM planner_state WHERE bot_id = ?"
        );
    }

    #[test]
    fn non_loopback_database_requires_verified_identity_tls() {
        let insecure =
            MySqlConnectOptions::from_str("mysql://bot:pass@db.example.com/bot_memory").unwrap();
        assert!(validate_connection_security(&insecure).is_err());

        let secure = MySqlConnectOptions::from_str(
            "mysql://bot:pass@db.example.com/bot_memory?ssl-mode=verify_identity",
        )
        .unwrap();
        assert!(validate_connection_security(&secure).is_ok());
    }
}
