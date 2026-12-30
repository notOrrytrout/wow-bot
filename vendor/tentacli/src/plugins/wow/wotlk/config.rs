use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Connection {
    pub host: String,
    pub account_name: String,
    pub password: String,
}

#[derive(Debug, Deserialize)]
pub struct Common {
    pub create_character_if_empty: bool,
}

#[derive(Debug, Deserialize)]
pub struct Autoselect {
    pub realm_name: String,
    pub character_name: String,
}

#[derive(Debug, Deserialize)]
pub struct Game {
    pub name: String,
    pub version: [u8; 3],
    pub build: u16,
    pub platform: String,
    pub os: String,
    pub locale: String,
    pub my_ip: String,
    pub timezone: u32,
}

#[derive(Debug, Deserialize)]
pub struct Config {
    pub connection: Option<Connection>,
    #[serde(default)]
    pub reconnect: Reconnect,
    pub game: Option<Game>,
    pub common: Option<Common>,
    pub autoselect: Option<Autoselect>,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Reconnect {
    pub max_invalid_proof_retries: u32,
    pub max_already_online_retries: u32,
}

impl Default for Reconnect {
    fn default() -> Self {
        Self {
            max_invalid_proof_retries: 3,
            max_already_online_retries: 3,
        }
    }
}

impl Reconnect {
    pub(super) fn load() -> Self {
        crate::client::ConfigParser::parse_from_file::<Config, _>("wow/wotlk/connection.toml")
            .map(|config| config.reconnect)
            .unwrap_or_default()
    }

    pub(super) fn policy(&self) -> crate::client::ReconnectPolicy {
        crate::client::ReconnectPolicy {
            max_consecutive_failures: self
                .max_invalid_proof_retries
                .max(self.max_already_online_retries),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_and_partial_reconnect_configs_use_defaults() {
        let cfg: Config = toml::from_str("").unwrap();
        assert_eq!(cfg.reconnect.max_invalid_proof_retries, 3);
        let cfg: Config = toml::from_str("[reconnect]\nmax_invalid_proof_retries = 0").unwrap();
        assert_eq!(cfg.reconnect.max_invalid_proof_retries, 0);
        assert_eq!(cfg.reconnect.max_already_online_retries, 3);
        assert_eq!(cfg.reconnect.policy().max_consecutive_failures, 3);
    }
}
