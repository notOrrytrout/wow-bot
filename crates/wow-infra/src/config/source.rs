use super::{
    app::{
        AccountConfig, AppConfig, DEFAULT_LOOPBACK_HOST, DEFAULT_PROXY_AUTH_PORT,
        DEFAULT_PROXY_BIND_HOST, DEFAULT_PROXY_WORLD_PORT, DEFAULT_TRANSPARENT_WORLD_PORT,
        DEFAULT_UPSTREAM_AUTH_PORT, DEFAULT_UPSTREAM_WORLD_PORT, ProxyConfig, UpstreamConfig,
    },
    runtime_data::{RuntimeDataPaths, RuntimeTuning},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashSet,
    env, fs,
    path::{Path, PathBuf},
};
use wow_domain::{AccountId, LaneId};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotRoster {
    #[serde(default)]
    version: Option<u32>,
    #[serde(default)]
    accounts: Vec<RosterAccount>,
    #[serde(default)]
    bots: Vec<RosterBot>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RosterAccount {
    id: String,
    username: String,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    password_env: Option<String>,
    #[serde(default)]
    use_proxy_credentials: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RosterBot {
    id: String,
    account: String,
    character: String,
    #[serde(default = "default_enabled")]
    enabled: bool,
    #[serde(default)]
    creation: Option<toml::Value>,
    #[serde(default)]
    realm_name: Option<String>,
}

fn default_enabled() -> bool {
    true
}

/// A known legacy tuning setting that does not affect runtime behavior.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct IgnoredRuntimeTuning {
    pub section: &'static str,
    pub key: &'static str,
}

// Accept known settings from older TOML files. Keep strict validation for other keys.
fn omit_legacy(
    table: &mut toml::Table,
    section: &'static str,
    keys: &[&'static str],
    notice: &mut impl FnMut(IgnoredRuntimeTuning),
) {
    for &key in keys {
        if table.remove(key).is_some() {
            notice(IgnoredRuntimeTuning { section, key });
        }
    }
}

fn parse_runtime_tuning(
    mut value: toml::Value,
    mut notice: impl FnMut(IgnoredRuntimeTuning),
) -> Result<RuntimeTuning> {
    let root = value.as_table_mut().context("expected a tuning table")?;
    omit_legacy(
        root,
        "runtime_tuning",
        &[
            "actions",
            "combat",
            "quests",
            "loot",
            "recovery",
            "session",
            "navigation",
            "observations",
            "dialogue",
        ],
        &mut notice,
    );
    if let Some(group) = root.get_mut("group").and_then(toml::Value::as_table_mut) {
        omit_legacy(
            group,
            "group",
            &[
                "leash_yards",
                "threat_delay_ms",
                "tank",
                "healer",
                "melee",
                "ranged",
                "support",
            ],
            &mut notice,
        );
    }
    if let Some(movement) = root.get_mut("movement").and_then(toml::Value::as_table_mut) {
        omit_legacy(
            movement,
            "movement",
            &[
                "no_progress_timeout_seconds",
                "server_correction_distance_yards",
                "progress_epsilon_yards",
                "ground_snap_max_delta_yards",
                "route_end_repair_max_distance_yards",
                "precision_final_stop_tolerance_yards",
                "resumed_action_final_stop_tolerance_yards",
                "generic_final_stop_tolerance_yards",
                "follow_replan_distance_yards",
                "max_elapsed_per_tick_ms",
                "packet_interval_ms",
                "heartbeat_interval_ms",
                "max_unmounted_run_speed_yards_per_second",
            ],
            &mut notice,
        );
    }
    if let Some(maintenance) = root
        .get_mut("maintenance")
        .and_then(toml::Value::as_table_mut)
    {
        omit_legacy(
            maintenance,
            "maintenance",
            &[
                "self_buff_retry_seconds",
                "party_buff_retry_seconds",
                "party_buff_candidate_range_yards",
                "rogue_poison_min_count",
                "rogue_poison_money_reserve_copper",
                "rogue_poison_vendor_retry_seconds",
                "rogue_poison_apply_retry_seconds",
                "mail_auto_collect_enabled",
                "auto_craft_enabled",
                "auto_craft_spell_ids",
            ],
            &mut notice,
        );
        if let Some(old) = maintenance.remove("bank_auto_deposit_enabled")
            && maintenance
                .insert("auto_bank_deposit_enabled".into(), old)
                .is_some()
        {
            bail!("duplicate bank deposit setting");
        }
    }
    // Older files store whole-yard distances as floating-point numbers.
    for (section, key) in [
        ("movement", "travel_speed_form_min_yards"),
        ("maintenance", "mount_min_travel_yards"),
    ] {
        if let Some(v) = root.get_mut(section).and_then(|s| s.get_mut(key))
            && let Some(n) = v.as_float()
        {
            if n.fract() != 0.0 || !(0.0..=f64::from(u32::MAX)).contains(&n) {
                bail!("expected whole yards for {section}.{key}");
            }
            *v = toml::Value::Integer(n as i64);
        }
    }
    Ok(value.try_into()?)
}

fn table<'a>(root: &'a toml::Value, path: &[&str]) -> Option<&'a toml::Value> {
    path.iter().try_fold(root, |value, key| value.get(*key))
}

// Missing legacy options retain defaults; a present malformed value must not
// look like a missing one.
fn optional_local_value<'a>(
    root: &'a toml::Value,
    path: &[&str],
) -> Result<Option<&'a toml::Value>> {
    let mut current = root;
    for (index, key) in path.iter().enumerate() {
        let table = current
            .as_table()
            .with_context(|| format!("{} must be a table", path[..index].join(".")))?;
        let Some(value) = table.get(*key) else {
            return Ok(None);
        };
        current = value;
    }
    Ok(Some(current))
}

fn optional_data_path(root: &toml::Value, path: &[&str]) -> Result<Option<PathBuf>> {
    optional_local_value(root, path)?
        .map(|value| {
            value
                .as_str()
                .filter(|path| !path.trim().is_empty())
                .map(PathBuf::from)
                .with_context(|| format!("{} must be a nonempty path string", path.join(".")))
        })
        .transpose()
}

fn string(root: &toml::Value, path: &[&str]) -> Option<String> {
    table(root, path)?.as_str().map(str::to_owned)
}

fn configured_number<T: TryFrom<i64>>(root: &toml::Value, path: &[&str]) -> Result<Option<T>> {
    optional_local_value(root, path)?
        .map(|value| {
            value
                .as_integer()
                .and_then(|value| T::try_from(value).ok())
                .with_context(|| format!("{} must be an integer in range", path.join(".")))
        })
        .transpose()
}

fn configured_nonempty_string(root: &toml::Value, path: &[&str]) -> Result<Option<String>> {
    optional_local_value(root, path)?
        .map(|value| {
            value
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .with_context(|| format!("{} must be a nonempty string", path.join(".")))
        })
        .transpose()
}

fn endpoint(
    root: &toml::Value,
    bind_path: &[&str],
    port_path: &[&str],
    default_port: u16,
) -> Result<String> {
    let port = configured_number::<u16>(root, port_path)?.unwrap_or(default_port);
    if let Some(bind) = configured_nonempty_string(root, bind_path)? {
        bind.parse::<std::net::SocketAddr>()
            .map_err(|_| anyhow::anyhow!("{} must be a socket address", bind_path.join(".")))?;
        return Ok(bind);
    }
    Ok(format!("{DEFAULT_PROXY_BIND_HOST}:{port}"))
}

fn resolve_from(parent: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        parent.join(path)
    }
}

#[derive(Clone, Copy)]
enum InputAccess {
    Restrict,
    Inspect,
}

fn secure_input_file(path: &Path, access: InputAccess) -> Result<()> {
    crate::security::paths::reject_symlink_path(path).with_context(|| {
        format!(
            "credential file must not use a symbolic link: {}",
            path.display()
        )
    })?;
    let metadata = fs::metadata(path)
        .with_context(|| format!("inspect credential file {}", path.display()))?;
    if !metadata.is_file() {
        bail!("credential path is not a regular file: {}", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            if matches!(access, InputAccess::Inspect) {
                bail!("credential file must already be restricted to owner access");
            }
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).with_context(|| {
                format!(
                    "restrict credential file {} to owner access",
                    path.display()
                )
            })?;
        }
    }
    #[cfg(not(unix))]
    if matches!(access, InputAccess::Inspect) {
        bail!("cannot verify owner access for inspection on this platform");
    }
    Ok(())
}

fn read_secure_toml<T: DeserializeOwned>(
    path: &Path,
    label: &str,
    access: InputAccess,
) -> Result<T> {
    secure_input_file(path, access)
        .with_context(|| format!("secure {label} {}", path.display()))?;
    let bytes = fs::read(path).with_context(|| format!("read {label} {}", path.display()))?;
    let source =
        decode_settings(&bytes).with_context(|| format!("decode {label} {}", path.display()))?;
    toml::from_str(&source).with_context(|| format!("parse {label} {}", path.display()))
}

// Windows PowerShell can write redirected text as UTF-16LE with a BOM.
fn decode_settings(bytes: &[u8]) -> Result<std::borrow::Cow<'_, str>> {
    if let Some(body) = bytes.strip_prefix(&[0xff, 0xfe]) {
        let (pairs, tail) = body.as_chunks::<2>();
        anyhow::ensure!(tail.is_empty(), "incomplete UTF-16LE settings file");
        let words: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
        return Ok(String::from_utf16(&words)?.into());
    }
    Ok(std::str::from_utf8(bytes)?
        .trim_start_matches('\u{feff}')
        .into())
}

/// Load the user-edited TOML config and roster, then build the supervisor's runtime config.
/// The JSON `AppConfig` remains a private runtime representation only.
pub fn load_toml(path: impl AsRef<Path>) -> Result<AppConfig> {
    load_toml_inner(path.as_ref(), InputAccess::Restrict, |notice| {
        tracing::warn!(
            section = notice.section,
            key = notice.key,
            "ignoring unsupported runtime tuning setting"
        );
    })
}

/// Inspect TOML without changing input file permissions. The returned config contains
/// private fields. Diagnostic callers must expose only explicitly selected fields.
pub fn load_toml_with_notices(
    path: impl AsRef<Path>,
) -> Result<(AppConfig, Vec<IgnoredRuntimeTuning>)> {
    let mut notices = Vec::new();
    let config = load_toml_inner(path.as_ref(), InputAccess::Inspect, |notice| {
        notices.push(notice);
    })?;
    Ok((config, notices))
}

/// Read the asset paths without loading the bot roster or modifying the TOML file.
pub fn load_runtime_data_toml(path: &Path) -> Result<RuntimeDataPaths> {
    let values = read_secure_toml(path, "TOML config", InputAccess::Inspect)?;
    runtime_data_paths(&values, path.parent().unwrap_or_else(|| Path::new(".")))
}

fn runtime_data_paths(values: &toml::Value, parent: &Path) -> Result<RuntimeDataPaths> {
    let root = optional_data_path(values, &["data_dir"])?.unwrap_or_else(|| PathBuf::from("data"));
    let override_path = |key| {
        optional_data_path(values, &["wow", key])
            .map(|path| path.map(|path| resolve_from(parent, path)))
    };
    Ok(RuntimeDataPaths {
        root: resolve_from(parent, root),
        dbc: override_path("dbc_dir")?,
        maps: override_path("maps_dir")?,
        vmaps: override_path("vmaps_dir")?,
        mmaps: override_path("mmaps_dir")?,
    })
}

fn load_toml_inner(
    path: &Path,
    access: InputAccess,
    notice: impl FnMut(IgnoredRuntimeTuning),
) -> Result<AppConfig> {
    let values: toml::Value = read_secure_toml(path, "TOML config", access)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));

    let roster_path = string(&values, &["bots", "roster_file"])
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("bots.toml"));
    let roster_path = resolve_from(parent, roster_path);
    let roster: BotRoster = read_secure_toml(&roster_path, "bot roster", access)?;
    if roster.version.is_some_and(|version| version != 1) {
        bail!(
            "unsupported bot roster version in {}",
            roster_path.display()
        );
    }

    let proxy_client_host =
        string(&values, &["proxy_client_host"]).unwrap_or_else(|| DEFAULT_LOOPBACK_HOST.to_owned());
    let wow_server_host =
        string(&values, &["wow_server_host"]).unwrap_or_else(|| DEFAULT_LOOPBACK_HOST.to_owned());
    let auth_host = string(&values, &["proxy", "upstream", "auth_host"])
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| wow_server_host.clone());
    let world_host = string(&values, &["proxy", "upstream", "world_host"])
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| wow_server_host.clone());
    let realm_name = string(&values, &["proxy", "upstream", "realm_name"])
        .or_else(|| string(&values, &["wow", "realm_name"]))
        .unwrap_or_else(|| "AzerothCore".to_owned());
    let mut config = AppConfig {
        setup_complete: true,
        ..AppConfig::default()
    };
    if let Some(database_url_env) = string(&values, &["memory", "database_url_env"]) {
        config.memory.database_url_env = database_url_env;
    }
    config.memory.required = values
        .get("memory")
        .and_then(|section| section.get("required"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(config.memory.required);
    if let Some(enabled) = optional_local_value(&values, &["debug", "enabled"])? {
        config.debug.enabled = enabled
            .as_bool()
            .context("debug.enabled must be a boolean")?;
    }
    config.runtime.control_bind = configured_nonempty_string(&values, &["server", "bind"])?
        .unwrap_or(config.runtime.control_bind);
    config.runtime.worker_queue =
        configured_number(&values, &["proxy", "limits", "worker_command_capacity"])?
            .unwrap_or(config.runtime.worker_queue);
    config.runtime.handshake_timeout_ms =
        configured_number(&values, &["proxy", "limits", "handshake_timeout_ms"])?
            .unwrap_or(config.runtime.handshake_timeout_ms);
    if let Some(tuning) = values.get("runtime_tuning") {
        config.runtime.runtime_tuning = parse_runtime_tuning(tuning.clone(), notice)
            .context("parse runtime_tuning settings")?;
    }
    config.runtime.runtime_data = runtime_data_paths(&values, parent)?;

    config.upstream = UpstreamConfig {
        auth_host,
        auth_port: configured_number(&values, &["proxy", "upstream", "auth_port"])?
            .unwrap_or(DEFAULT_UPSTREAM_AUTH_PORT),
        world_host,
        world_port: configured_number(&values, &["proxy", "upstream", "world_port"])?
            .unwrap_or(DEFAULT_UPSTREAM_WORLD_PORT),
        realm_name,
    };
    let passthrough_port =
        configured_number::<u16>(&values, &["proxy", "account", "passthrough_world_port"])?
            .unwrap_or(DEFAULT_TRANSPARENT_WORLD_PORT);
    config.proxy = ProxyConfig {
        auth_bind: endpoint(
            &values,
            &["proxy", "player", "auth_bind"],
            &["proxy", "player", "auth_port"],
            DEFAULT_PROXY_AUTH_PORT,
        )?,
        world_bind: endpoint(
            &values,
            &["proxy", "player", "world_bind"],
            &["proxy", "player", "world_port"],
            DEFAULT_PROXY_WORLD_PORT,
        )?,
        transparent_world_bind: format!("{DEFAULT_PROXY_BIND_HOST}:{passthrough_port}"),
        advertise_host: string(&values, &["proxy", "player", "advertise_host"])
            .filter(|value| !value.is_empty())
            .unwrap_or(proxy_client_host),
        max_pre_auth_connections: configured_number(
            &values,
            &["proxy", "limits", "max_pre_auth_connections"],
        )?
        .unwrap_or(config.proxy.max_pre_auth_connections),
        max_pre_auth_connections_per_ip: configured_number(
            &values,
            &["proxy", "limits", "max_pre_auth_connections_per_ip"],
        )?
        .unwrap_or(config.proxy.max_pre_auth_connections_per_ip),
        warden_client_image: string(&values, &["proxy", "warden_client_image"]).map(PathBuf::from),
    };

    let proxy_password = string(&values, &["proxy", "account", "password"]);
    let proxy_password_env = string(&values, &["proxy", "account", "password_env"]);
    let mut active_accounts = HashSet::new();
    let mut names = HashSet::new();
    let mut configured_accounts = Vec::<(&RosterAccount, Option<&RosterBot>)>::new();
    for bot in roster.bots.iter().filter(|bot| bot.enabled) {
        let _ = (&bot.creation, &bot.realm_name);
        if !active_accounts.insert(bot.account.clone()) {
            bail!(
                "enabled bots use account {:?} more than once; this supervisor starts one session per account",
                bot.account
            );
        }
    }
    for bot in &roster.bots {
        if configured_accounts
            .iter()
            .any(|(account, _)| account.id == bot.account)
        {
            continue;
        }
        let account = roster
            .accounts
            .iter()
            .find(|account| account.id == bot.account)
            .with_context(|| {
                format!(
                    "bot {:?} references missing account {:?}",
                    bot.id, bot.account
                )
            })?;
        let representative = roster
            .bots
            .iter()
            .find(|candidate| candidate.account == bot.account && candidate.enabled)
            .unwrap_or(bot);
        configured_accounts.push((account, Some(representative)));
    }
    if configured_accounts.is_empty() {
        bail!(
            "bot roster {} has no [[bots]] entries",
            roster_path.display()
        );
    }
    for (account, bot) in configured_accounts {
        let password = account
            .password
            .clone()
            .or_else(|| {
                account
                    .password_env
                    .as_deref()
                    .and_then(|name| env::var(name).ok())
            })
            .or_else(|| {
                account
                    .use_proxy_credentials
                    .then(|| proxy_password.clone())
                    .flatten()
            })
            .or_else(|| {
                account
                    .use_proxy_credentials
                    .then(|| {
                        proxy_password_env
                            .as_deref()
                            .and_then(|name| env::var(name).ok())
                    })
                    .flatten()
            })
            .with_context(|| {
                format!(
                    "account {:?} needs password or password_env in bots.toml",
                    account.id
                )
            })?;
        if !names.insert(account.username.to_ascii_uppercase()) {
            bail!(
                "bot roster contains duplicate account username {:?}",
                account.username
            );
        }
        let index = u64::try_from(config.accounts.len() + 1).context("too many routed accounts")?;
        config.accounts.push(AccountConfig {
            lane: LaneId::new(index),
            account: AccountId::new(index),
            account_name: account.username.clone(),
            bot_id: bot
                .map(|entry| entry.id.clone())
                .unwrap_or_else(|| account.username.clone()),
            password,
            character: bot.map(|entry| entry.character.clone()).unwrap_or_default(),
            enabled: active_accounts.contains(&account.id),
        });
    }
    config.validate().map_err(anyhow::Error::msg)?;
    tracing::info!(config=%path.display(), roster=%roster_path.display(), accounts=config.accounts.len(), "loaded user TOML configuration and bot roster");
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn windows_settings_preserve_unicode_paths_and_reject_truncated_text() {
        let text = "data_dir = 'C:\\Game Data\\雪'\r\n";
        let mut wide = vec![0xff, 0xfe];
        wide.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        assert_eq!(decode_settings(&wide).unwrap(), text);
        assert_eq!(
            decode_settings(format!("\u{feff}{text}").as_bytes()).unwrap(),
            text
        );
        wide.pop();
        assert!(decode_settings(&wide).is_err());
        assert!(decode_settings(&[0xff, 0xfe, 0x00, 0xd8]).is_err());
    }

    #[test]
    fn legacy_tuning_keeps_supported_values() {
        let mut notices = Vec::new();
        let tuning = parse_runtime_tuning(
            toml::from_str(
                r#"
[actions]
spell_cast_timeout_seconds = "must-not-appear-in-notices"
[movement]
travel_speed_form_min_yards = 42.0
heartbeat_interval_ms = 300
[maintenance]
mount_min_travel_yards = 75.0
auto_mount_enabled = true
bank_auto_deposit_enabled = false
mail_auto_collect_enabled = true
[group.healer]
follow_start_yards = 10
[group.loot]
need_usable_upgrades = true
"#,
            )
            .unwrap(),
            |notice| notices.push(notice),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(notices).unwrap(),
            serde_json::json!([
                {"section": "runtime_tuning", "key": "actions"},
                {"section": "group", "key": "healer"},
                {"section": "movement", "key": "heartbeat_interval_ms"},
                {"section": "maintenance", "key": "mail_auto_collect_enabled"}
            ])
        );
        assert_eq!(tuning.movement.travel_speed_form_min_yards, 42);
        assert_eq!(tuning.maintenance.mount_min_travel_yards, 75);
        assert!(tuning.maintenance.auto_mount_enabled);
        assert!(!tuning.maintenance.auto_bank_deposit_enabled);
        assert!(tuning.group.loot.need_usable_upgrades);
    }

    #[test]
    fn tuning_rejects_typos_ambiguous_keys_and_invalid_distances() {
        for input in [
            "[group]\nthreat_delay_mss = 1",
            "[maintenance]\nbank_auto_deposit_enabled = true\nauto_bank_deposit_enabled = false",
            "[movement]\ntravel_speed_form_min_yards = 2.5",
            "[maintenance]\nmount_min_travel_yards = 4294967296.0",
        ] {
            assert!(parse_runtime_tuning(toml::from_str(input).unwrap(), |_| {}).is_err());
        }
    }

    #[test]
    fn legacy_local_options_reject_present_malformed_values_and_resolve_valid_paths() {
        let directory = synthetic_directory("local-options");
        let path = directory.join("config.toml");
        let result = (|| -> Result<()> {
            fs::write(
                directory.join("bots.toml"),
                r#"version = 1
[[accounts]]
id = "fixture-account"
username = "fixture-user"
password = "synthetic-not-secret"
[[bots]]
id = "fixture-bot"
account = "fixture-account"
character = "Fixture"
"#,
            )?;
            for (input, expected) in [
                ("debug = 1", "debug must be a table"),
                ("[debug]\nenabled = 1", "debug.enabled must be a boolean"),
                ("data_dir = true", "data_dir must be a nonempty path string"),
                (
                    "[server]\nbind = true",
                    "server.bind must be a nonempty string",
                ),
                (
                    "[proxy.player]\nauth_bind = 1234",
                    "proxy.player.auth_bind must be a nonempty string",
                ),
                (
                    "[proxy.player]\nworld_bind = ''",
                    "proxy.player.world_bind must be a nonempty string",
                ),
                (
                    "[proxy.player]\nworld_bind = 'not-an-address'",
                    "proxy.player.world_bind must be a socket address",
                ),
                (
                    "[proxy.player]\nauth_bind = '127.0.0.1:3725'\nauth_port = -1",
                    "proxy.player.auth_port must be an integer in range",
                ),
                (
                    "[proxy.upstream]\nauth_port = 65536",
                    "proxy.upstream.auth_port must be an integer in range",
                ),
                (
                    "[proxy.limits]\nworker_command_capacity = '5'",
                    "proxy.limits.worker_command_capacity must be an integer in range",
                ),
                (
                    "[proxy.account]\npassthrough_world_port = '8088'",
                    "proxy.account.passthrough_world_port must be an integer in range",
                ),
                (
                    "[wow]\ndbc_dir = ''",
                    "wow.dbc_dir must be a nonempty path string",
                ),
            ] {
                fs::write(&path, input)?;
                let error = load_toml(&path)
                    .err()
                    .with_context(|| format!("accepted {input}"))?;
                assert!(error.to_string().contains(expected), "{error:#}");
            }
            fs::write(&path, "data_dir = 'assets'\n[wow]\ndbc_dir = 'override'")?;
            let resolved = load_toml(&path)?.runtime.runtime_data.resolved();
            assert_eq!(resolved.dbc, directory.join("override"));
            assert_eq!(resolved.maps, directory.join("assets/maps"));

            fs::write(
                &path,
                "[proxy.player]\nauth_bind = '127.0.0.1:3900'\nworld_port = 3901",
            )?;
            let configured = load_toml(&path)?;
            assert_eq!(configured.proxy.auth_bind, "127.0.0.1:3900");
            assert_eq!(
                configured.proxy.world_bind,
                format!("{DEFAULT_PROXY_BIND_HOST}:3901")
            );

            fs::write(
                &path,
                "[proxy.limits]\nworker_command_capacity = 17\nhandshake_timeout_ms = 'obsolete value'",
            )?;
            assert!(load_toml_with_notices(&path).is_err());
            fs::write(&path, "[proxy.limits]\nhandshake_timeout_ms = 3750")?;
            let (configured, notices) = load_toml_with_notices(&path)?;
            assert!(notices.is_empty());
            assert_eq!(configured.runtime.handshake_timeout_ms, 3750);

            let json_path = directory.join("truncated.json");
            let truncated = br#"{"runtime":{"runtime_tuning":"#;
            fs::write(&json_path, truncated)?;
            let error = AppConfig::load_or_create(&json_path)
                .err()
                .context("accepted truncated config")?;
            assert!(error.contains("failed to parse"), "{error}");
            assert_eq!(fs::read(&json_path)?, truncated);
            Ok(())
        })();
        fs::remove_dir_all(&directory).unwrap();
        result.unwrap();
    }

    static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

    fn synthetic_directory(name: &str) -> PathBuf {
        let unique = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        // macOS exposes TMPDIR through the /var symlink.
        let directory = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("wow-infra-{name}-{}-{unique}", std::process::id()));
        fs::create_dir(&directory).unwrap();
        directory
    }

    #[test]
    fn first_run_templates_load_one_lane_with_relative_data_and_roster() {
        let dir = synthetic_directory("first run");
        let config = dir.join("config.toml");
        fs::write(&config, include_str!("../../../../config.example.toml")).unwrap();
        let roster = include_str!("../../../../bots.example.toml").replace(
            "password_env = 'WOW_TEST_PASSWORD'",
            "password = 'fixture-only'",
        );
        fs::write(dir.join("bots.toml"), roster).unwrap();
        let loaded = load_toml(&config).unwrap();
        assert_eq!(loaded.runtime.runtime_data.root, dir.join("data"));
        assert_eq!(loaded.accounts.len(), 1);
        assert_eq!(loaded.accounts[0].lane, LaneId::new(1));
        assert!(loaded.accounts[0].enabled);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn legacy_toml_uses_shared_ports_and_runtime_tuning_defaults() {
        let directory = synthetic_directory("runtime-tuning");
        let config_path = directory.join("config.toml");
        let roster_path = directory.join("bots.toml");
        fs::write(
            &config_path,
            r#"
[bots]
roster_file = "bots.toml"

[memory]
database_url_env = "TEST_BOT_DB_URL"
required = false

[debug]
enabled = true

[runtime_tuning.movement]
travel_speed_form_min_yards = 30
path_straightness = 0.75
route_end_repair_max_distance_yards = 15

[runtime_tuning.maintenance]
auto_mount_enabled = true
mount_min_travel_yards = 80

[runtime_tuning.group]
threat_delay_ms = 4200

[runtime_tuning.group.loot]
need_usable_upgrades = true
greed_non_upgrades = true
disenchant_non_upgrades = false
max_need_quality = 3
"#,
        )
        .unwrap();
        fs::write(
            &roster_path,
            r#"
[[accounts]]
id = "test-account"
username = "test-user"
password = "test-password"

[[bots]]
id = "test-bot"
account = "test-account"
character = "Test Character"
"#,
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&roster_path, fs::Permissions::from_mode(0o644)).unwrap();
            let error = load_toml_with_notices(&config_path).unwrap_err();
            assert_eq!(
                error.root_cause().to_string(),
                "credential file must already be restricted to owner access"
            );
            assert_eq!(
                fs::metadata(&roster_path).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }
        let config = load_toml(&config_path).unwrap();
        #[cfg(unix)]
        {
            let (inspected, notices) = load_toml_with_notices(&config_path).unwrap();
            assert_eq!(
                notices,
                [
                    IgnoredRuntimeTuning {
                        section: "group",
                        key: "threat_delay_ms"
                    },
                    IgnoredRuntimeTuning {
                        section: "movement",
                        key: "route_end_repair_max_distance_yards"
                    },
                ]
            );
            assert_eq!(
                serde_json::to_value(inspected.runtime.runtime_tuning).unwrap(),
                serde_json::to_value(&config.runtime.runtime_tuning).unwrap(),
            );
        }
        let defaults = AppConfig::default();
        assert_eq!(config.memory.database_url_env, "TEST_BOT_DB_URL");
        assert!(!config.memory.required);
        assert!(config.debug.enabled);
        assert_eq!(config.accounts[0].bot_id, "test-bot");
        assert_eq!(config.upstream.auth_port, defaults.upstream.auth_port);
        assert_eq!(config.upstream.world_port, defaults.upstream.world_port);
        assert_eq!(config.proxy.auth_bind, defaults.proxy.auth_bind);
        assert_eq!(config.proxy.world_bind, defaults.proxy.world_bind);
        assert_eq!(
            config.proxy.transparent_world_bind,
            defaults.proxy.transparent_world_bind
        );
        assert_eq!(
            config
                .runtime
                .runtime_tuning
                .movement
                .travel_speed_form_min_yards,
            30
        );
        assert_eq!(
            config.runtime.runtime_tuning.movement.path_straightness,
            0.75
        );
        assert!(config.runtime.runtime_tuning.maintenance.auto_mount_enabled);
        assert!(
            serde_json::to_value(&config.runtime.runtime_tuning.group)
                .unwrap()
                .get("threat_delay_ms")
                .is_none()
        );
        assert!(
            config
                .runtime
                .runtime_tuning
                .group
                .loot
                .need_usable_upgrades
        );
        assert!(config.runtime.runtime_tuning.group.loot.greed_non_upgrades);
        assert!(
            !config
                .runtime
                .runtime_tuning
                .group
                .loot
                .disenchant_non_upgrades
        );
        assert_eq!(
            config.runtime.runtime_tuning.group.loot.max_need_quality(),
            3
        );
        assert_eq!(
            config
                .runtime
                .runtime_tuning
                .maintenance
                .mount_min_travel_yards,
            80
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [&config_path, &roster_path] {
                assert_eq!(
                    fs::metadata(path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }

        fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn toml_config_and_roster_loaders_keep_symlink_error_context() {
        use std::os::unix::fs::symlink;

        let unique = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let directory = Path::new("/private/tmp").join(format!(
            "wow-infra-secure-toml-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let config_path = directory.join("config.toml");
        let config_link = directory.join("config-link.toml");
        let roster_path = directory.join("bots.toml");
        let roster_link = directory.join("roster-link.toml");
        fs::write(&config_path, "[bots]\nroster_file = 'bots.toml'\n").unwrap();
        fs::write(&roster_path, "").unwrap();
        symlink(&config_path, &config_link).unwrap();
        symlink(&roster_path, &roster_link).unwrap();

        let config_error = load_toml(&config_link).unwrap_err().to_string();
        assert!(config_error.contains("secure TOML config"));

        fs::write(&config_path, "[bots]\nroster_file = 'roster-link.toml'\n").unwrap();
        let roster_error = load_toml(&config_path).unwrap_err().to_string();
        assert!(roster_error.contains("secure bot roster"));

        fs::remove_dir_all(directory).unwrap();
    }
}
