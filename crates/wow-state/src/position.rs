use serde::{Deserialize, Serialize};
use wow_domain::WorldPosition;

/// Stock ground-falling flags. Controlled flight admission is separate.
pub fn has_ground_falling_flag(flags: u32) -> bool {
    flags & (0x0000_1000 | 0x0000_2000) != 0
}

/// Stock movement flags that prohibit claiming a stationary pose.
pub const MOVING_FLAGS: u32 = 0x04C0_30CF;
pub fn has_movement_flags(flags: u32) -> bool {
    flags & MOVING_FLAGS != 0
}

/// Movement timestamps wrap at u32::MAX.
pub fn movement_time_is_newer(sample: u32, previous: u32) -> bool {
    let difference = sample.wrapping_sub(previous);
    difference != 0 && difference < 0x8000_0000
}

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
