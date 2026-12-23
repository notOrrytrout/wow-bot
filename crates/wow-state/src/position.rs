use serde::{Deserialize, Serialize};
use wow_domain::WorldPosition;

/// Provenance of the current operational pose, not a claim that a local write
/// was accepted or echoed by the world server.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MovementProvenance {
    #[default]
    Unknown,
    Server,
    BotPrediction,
    PlayerPrediction,
    ProxyPrediction,
}

impl MovementProvenance {
    pub fn is_prediction(self) -> bool {
        matches!(
            self,
            Self::BotPrediction | Self::PlayerPrediction | Self::ProxyPrediction
        )
    }

    pub fn is_server(self) -> bool {
        self == Self::Server
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PositionState {
    pub player: Option<WorldPosition>,
    #[serde(default)]
    pub provenance: MovementProvenance,
    pub moving: bool,
    pub flags: u32,
    pub client_time: u32,
    #[serde(default)]
    pub run_speed_yards_per_second: Option<f32>,
}
