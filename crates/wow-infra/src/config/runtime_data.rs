use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeDataPaths {
    pub root: PathBuf,
    pub dbc: Option<PathBuf>,
    pub maps: Option<PathBuf>,
    pub vmaps: Option<PathBuf>,
    pub mmaps: Option<PathBuf>,
}

impl RuntimeDataPaths {
    pub fn resolved(&self) -> ResolvedRuntimeDataPaths {
        ResolvedRuntimeDataPaths {
            dbc: self.dbc.clone().unwrap_or_else(|| self.root.join("dbc")),
            maps: self.maps.clone().unwrap_or_else(|| self.root.join("maps")),
            vmaps: self
                .vmaps
                .clone()
                .unwrap_or_else(|| self.root.join("vmaps")),
            mmaps: self
                .mmaps
                .clone()
                .unwrap_or_else(|| self.root.join("mmaps")),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedRuntimeDataPaths {
    pub dbc: PathBuf,
    pub maps: PathBuf,
    pub vmaps: PathBuf,
    pub mmaps: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeConfig {
    pub data_dir: PathBuf,
    pub control_bind: String,
    pub worker_queue: usize,
    pub handshake_timeout_ms: u64,
    pub runtime_data: RuntimeDataPaths,
    #[serde(default)]
    pub runtime_tuning: RuntimeTuning,
}

#[derive(Clone, Debug, Default)]
struct IgnoredLegacyTuning;

fn ignore_legacy_tuning<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<IgnoredLegacyTuning, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| IgnoredLegacyTuning)
}

/// Settings that tune autonomous movement and maintenance behavior.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeTuning {
    pub movement: MovementTuning,
    pub maintenance: MaintenanceTuning,
    pub group: GroupTuning,
    pub character_development: CharacterDevelopmentTuning,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CharacterDevelopmentTuning {
    pub auto_talents: bool,
    /// Optional reviewed tree for a fresh character. Existing choices win.
    #[serde(deserialize_with = "deserialize_specialization_tree")]
    pub specialization_tree: Option<u8>,
}

fn deserialize_specialization_tree<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u8>, D::Error> {
    let value = Option::<u8>::deserialize(deserializer)?;
    if value.is_some_and(|tree| tree >= 3) {
        return Err(serde::de::Error::custom(
            "specialization_tree must be 0, 1, or 2",
        ));
    }
    Ok(value)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MovementTuning {
    pub travel_speed_form_min_yards: u32,
    /// Prefer direct routes. Lower values allow bounded waypoint variation on long trips.
    pub path_straightness: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MaintenanceTuning {
    /// Automatically use verified known ground mounts when travel is safe; explicit false disables.
    pub auto_mount_enabled: bool,
    /// Use only reviewed same-map direct routes with supported flight completion; default off.
    pub auto_taxi_enabled: bool,
    /// Opt in to setting a distant homebind at a nearby confirmed innkeeper.
    pub auto_bind_inn_enabled: bool,
    /// Opt in to using an owned Hearthstone for a substantially shorter service trip.
    pub auto_hearthstone_enabled: bool,
    /// Detour to recent mailboxes only with observed pending mail and economy permissions.
    pub auto_mailbox_travel_enabled: bool,
    pub mount_min_travel_yards: u32,
    /// Deposit safe profession materials when backpack space is critically low.
    pub auto_bank_deposit_enabled: bool,
    /// Explicitly verified realm-specific terms. Absent by default; never infer loaded fees from source defaults.
    pub auction_fee_terms: Option<AuctionFeeTerms>,
    /// Bootstrap selected profession skills when a safe matching trainer is nearby.
    pub auto_professions_enabled: bool,
    pub professions: ProfessionTrainingSelection,
    /// Item IDs that automatic bank deposits must keep in the backpack.
    pub bank_keep_item_ids: Vec<u32>,
}

/// No auction mutation is enabled merely by supplying terms. A future
/// listing dispatcher must also match this realm and live auction-house ID.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuctionFeeTerms {
    pub realm: String,
    pub house: u32,
    /// Effective verified 12-hour deposit percent (not the raw DBC base percent).
    pub deposit_percent: u32,
    pub cut_percent: u32,
    pub minimum_deposit: u32,
}

/// Missing configuration preserves class-based primary defaults. An explicit
/// empty list disables new primary training without removing learned skills.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfessionTrainingSelection {
    #[serde(deserialize_with = "deserialize_primary_professions")]
    pub primary: Option<Vec<PrimaryProfession>>,
    /// Opportunistically train First Aid from a matching current trainer list.
    pub first_aid: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrimaryProfession {
    Alchemy,
    Blacksmithing,
    Enchanting,
    Engineering,
    Herbalism,
    Inscription,
    Jewelcrafting,
    Leatherworking,
    Mining,
    Skinning,
    Tailoring,
}

impl PrimaryProfession {
    pub const ALL: [Self; 11] = [
        Self::Alchemy,
        Self::Blacksmithing,
        Self::Enchanting,
        Self::Engineering,
        Self::Herbalism,
        Self::Inscription,
        Self::Jewelcrafting,
        Self::Leatherworking,
        Self::Mining,
        Self::Skinning,
        Self::Tailoring,
    ];

    pub const fn skill(self) -> u32 {
        match self {
            Self::Alchemy => 171,
            Self::Blacksmithing => 164,
            Self::Enchanting => 333,
            Self::Engineering => 202,
            Self::Herbalism => 182,
            Self::Inscription => 773,
            Self::Jewelcrafting => 755,
            Self::Leatherworking => 165,
            Self::Mining => 186,
            Self::Skinning => 393,
            Self::Tailoring => 197,
        }
    }
}

fn deserialize_primary_professions<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<PrimaryProfession>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let choices = Option::<Vec<PrimaryProfession>>::deserialize(deserializer)?;
    if let Some(choices) = &choices
        && (choices.len() > 2 || (choices.len() == 2 && choices[0] == choices[1]))
    {
        return Err(serde::de::Error::custom(
            "expected at most two distinct primary professions",
        ));
    }
    Ok(choices)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GroupTuning {
    // Legacy input is accepted for existing profiles, never retained or emitted.
    #[serde(
        default,
        rename = "threat_delay_ms",
        skip_serializing,
        deserialize_with = "ignore_legacy_tuning"
    )]
    _legacy_threat_delay: IgnoredLegacyTuning,
    pub loot: GroupLootTuning,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GroupLootTuning {
    /// Need only for a usable item with authoritative evidence that it improves equipment.
    pub need_usable_upgrades: bool,
    /// Greed on known non-upgrades when the server allows it.
    pub greed_non_upgrades: bool,
    /// Disenchant known non-upgrades when the server allows it.
    pub disenchant_non_upgrades: bool,
    /// Highest item quality for automatic need votes.
    pub max_need_quality: u32,
}

impl GroupLootTuning {
    pub fn max_need_quality(&self) -> u32 {
        self.max_need_quality.min(7)
    }
}

impl Default for MovementTuning {
    fn default() -> Self {
        Self {
            travel_speed_form_min_yards: 30,
            path_straightness: 1.0,
        }
    }
}

impl Default for MaintenanceTuning {
    fn default() -> Self {
        Self {
            auto_mount_enabled: true,
            auto_taxi_enabled: false,
            auto_bind_inn_enabled: false,
            auto_hearthstone_enabled: false,
            auto_mailbox_travel_enabled: false,
            mount_min_travel_yards: 80,
            auto_bank_deposit_enabled: true,
            auction_fee_terms: None,
            auto_professions_enabled: true,
            professions: ProfessionTrainingSelection::default(),
            bank_keep_item_ids: Vec::new(),
        }
    }
}

impl Default for GroupTuning {
    fn default() -> Self {
        Self {
            _legacy_threat_delay: IgnoredLegacyTuning,
            loot: GroupLootTuning::default(),
        }
    }
}

impl Default for GroupLootTuning {
    fn default() -> Self {
        Self {
            need_usable_upgrades: false,
            greed_non_upgrades: false,
            disenchant_non_upgrades: false,
            max_need_quality: 4,
        }
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            data_dir: "data".into(),
            control_bind: "127.0.0.1:7878".into(),
            worker_queue: 256,
            handshake_timeout_ms: 10_000,
            runtime_data: RuntimeDataPaths {
                root: "data".into(),
                dbc: None,
                maps: None,
                vmaps: None,
                mmaps: None,
            },
            runtime_tuning: RuntimeTuning::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_json_runtime_config_defaults_mount_enabled_and_explicit_false_is_preserved() {
        let config: RuntimeConfig = serde_json::from_str(
            r#"{
                "data_dir":"data",
                "control_bind":"127.0.0.1:7878",
                "worker_queue":256,
                "handshake_timeout_ms":10000,
                "runtime_data":{"root":"data","dbc":null,"maps":null,"vmaps":null,"mmaps":null}
            }"#,
        )
        .unwrap();
        assert_eq!(config.handshake_timeout_ms, 10_000);
        assert_eq!(
            serde_json::to_value(&config).unwrap()["handshake_timeout_ms"],
            10_000
        );
        assert!(
            super::super::validation::validate(&RuntimeConfig {
                handshake_timeout_ms: 0,
                ..config.clone()
            })
            .is_err()
        );
        assert_eq!(
            config.runtime_tuning.movement.travel_speed_form_min_yards,
            30
        );
        assert_eq!(config.runtime_tuning.movement.path_straightness, 1.0);
        assert!(config.runtime_tuning.maintenance.auto_mount_enabled);
        let disabled: MaintenanceTuning =
            serde_json::from_value(serde_json::json!({"auto_mount_enabled": false})).unwrap();
        assert!(!disabled.auto_mount_enabled);
        assert_eq!(config.runtime_tuning.maintenance.mount_min_travel_yards, 80);
        assert!(config.runtime_tuning.maintenance.auto_bank_deposit_enabled);
        assert!(config.runtime_tuning.maintenance.auto_professions_enabled);
        assert!(
            config
                .runtime_tuning
                .maintenance
                .bank_keep_item_ids
                .is_empty()
        );
        assert!(
            serde_json::to_value(&config.runtime_tuning.group)
                .unwrap()
                .get("threat_delay_ms")
                .is_none()
        );
    }

    #[test]
    fn group_legacy_threat_delay_is_ignored_and_never_serialized() {
        for value in [
            serde_json::json!(4200),
            serde_json::json!(0),
            serde_json::json!("obsolete"),
        ] {
            let tuning: GroupTuning =
                serde_json::from_value(serde_json::json!({"threat_delay_ms":value})).unwrap();
            let serialized = serde_json::to_value(tuning).unwrap();
            assert!(serialized.get("threat_delay_ms").is_none());
        }
    }

    #[test]
    fn group_loot_choices_require_explicit_configuration_and_bound_quality() {
        let default = GroupLootTuning::default();
        assert!(!default.need_usable_upgrades);
        assert!(!default.greed_non_upgrades);
        assert!(!default.disenchant_non_upgrades);
        assert_eq!(default.max_need_quality(), 4);

        let configured: GroupLootTuning = serde_json::from_str(
            r#"{
                "need_usable_upgrades": true,
                "greed_non_upgrades": true,
                "disenchant_non_upgrades": false,
                "max_need_quality": 99
            }"#,
        )
        .unwrap();
        assert!(configured.need_usable_upgrades);
        assert!(configured.greed_non_upgrades);
        assert_eq!(configured.max_need_quality(), 7);
    }
}

#[cfg(test)]
mod profession_selection_tests {
    use super::*;

    #[test]
    fn named_primary_selection_is_bounded_and_opt_in_for_first_aid() {
        let parse = |json| serde_json::from_str::<ProfessionTrainingSelection>(json);
        let defaults = parse("{}").unwrap();
        assert_eq!(defaults.primary, None);
        assert!(!defaults.first_aid);
        let explicit =
            parse(r#"{"primary":["inscription","jewelcrafting"],"first_aid":true}"#).unwrap();
        assert_eq!(
            explicit.primary,
            Some(vec![
                PrimaryProfession::Inscription,
                PrimaryProfession::Jewelcrafting
            ])
        );
        assert!(explicit.first_aid);
        assert_eq!(parse(r#"{"primary":[]}"#).unwrap().primary, Some(vec![]));
        for bad in [
            r#"{"primary":["alchemy","alchemy"]}"#,
            r#"{"primary":["alchemy","mining","skinning"]}"#,
            r#"{"primary":["first_aid"]}"#,
            r#"{"primary":["archaeology"]}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
mod character_development_tests {
    use super::*;

    #[test]
    fn auto_talents_is_disabled_and_specialization_is_validated() {
        let defaults: RuntimeTuning = serde_json::from_str("{}").unwrap();
        assert!(!defaults.character_development.auto_talents);
        assert!(!defaults.maintenance.auto_bind_inn_enabled);
        assert!(!defaults.maintenance.auto_hearthstone_enabled);
        assert!(!defaults.maintenance.auto_mailbox_travel_enabled);
        assert!(defaults.character_development.specialization_tree.is_none());
        let config: RuntimeTuning =
            toml::from_str("[character_development]\nauto_talents = true\nspecialization_tree = 2")
                .unwrap();
        assert!(config.character_development.auto_talents);
        assert_eq!(config.character_development.specialization_tree, Some(2));
        assert!(
            serde_json::from_str::<RuntimeTuning>(
                r#"{"character_development":{"specialization_tree":3}}"#,
            )
            .is_err()
        );
    }
}
