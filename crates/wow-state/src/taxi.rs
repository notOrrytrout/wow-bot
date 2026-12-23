use serde::{Deserialize, Serialize};
use wow_domain::EntityId;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaxiMenu {
    pub flightmaster: EntityId,
    pub source: u32,
    pub known_nodes: Vec<u32>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TaxiState {
    pub attended: bool,
    #[serde(default)]
    pub headless_completion: bool,
    pub menu: Option<TaxiMenu>,
    pub menu_generation: u64,
    pub flight_generation: u64,
    pub completed_generation: u64,
    pub reply_generation: u64,
    pub last_reply: Option<bool>,
    pub in_flight: bool,
    pub awaiting_flight: bool,
}
impl TaxiState {
    pub fn direct_flight_available(&self) -> bool {
        self.attended || self.headless_completion
    }

    pub fn blocks_commands(&self) -> bool {
        self.in_flight || self.awaiting_flight
    }
    pub fn observe_reply(&mut self, accepted: bool) {
        self.reply_generation = self.reply_generation.wrapping_add(1);
        self.last_reply = Some(accepted);
        self.awaiting_flight = accepted && !self.in_flight;
        self.menu = None;
    }
    pub fn observe_unit_flags(&mut self, flags: u32) {
        let flying = flags & 0x0010_0000 != 0;
        if flying {
            if !self.in_flight {
                self.flight_generation = self.flight_generation.wrapping_add(1);
            }
            self.in_flight = true;
            self.awaiting_flight = false;
            self.menu = None;
        } else if self.in_flight {
            self.in_flight = false;
            self.awaiting_flight = false;
            self.menu = None;
            self.completed_generation = self.flight_generation;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn taxi_success_and_missing_flags_never_assert_landing() {
        let mut state = TaxiState::default();
        state.observe_reply(true);
        state.observe_unit_flags(0);
        assert!(state.blocks_commands());
        assert_eq!(state.completed_generation, 0);
        state.observe_unit_flags(0x0010_0000);
        assert!(state.in_flight);
        state.observe_unit_flags(0);
        assert!(!state.blocks_commands());
        assert_eq!(state.completed_generation, 1);
        state.observe_reply(false);
        assert!(!state.blocks_commands());
    }
}
