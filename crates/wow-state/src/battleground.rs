use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// AzerothCore PLAYER_MAX_BATTLEGROUND_QUEUES.
pub const BATTLEGROUND_QUEUE_SLOT_COUNT: u32 = 2;

pub const fn valid_queue_slot(slot: u32) -> bool {
    slot < BATTLEGROUND_QUEUE_SLOT_COUNT
}

/// The status reported for one client battleground queue slot.
///
/// Unknown values remain available so newer server states are not confused
/// with an empty queue slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BattlegroundQueueStatus {
    None,
    WaitQueue,
    WaitJoin,
    InProgress,
    WaitLeave,
    Unknown(u32),
}

impl BattlegroundQueueStatus {
    pub fn from_raw(value: u32) -> Self {
        match value {
            0 => Self::None,
            1 => Self::WaitQueue,
            2 => Self::WaitJoin,
            3 => Self::InProgress,
            4 => Self::WaitLeave,
            value => Self::Unknown(value),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BattlegroundQueueState {
    pub queue_slot: u32,
    pub battleground_type_id: Option<u32>,
    pub status: BattlegroundQueueStatus,
    pub map_id: Option<u32>,
    pub invite_timeout_ms: Option<u32>,
    #[serde(default)]
    pub invite_expires_at_ms: Option<u64>,
    pub elapsed_time_ms: Option<u32>,
    pub auto_leave_time_ms: Option<u32>,
    pub team_alliance: Option<bool>,
}

impl BattlegroundQueueState {
    pub fn invitation_is_live(&self, now_ms: u64) -> bool {
        self.status == BattlegroundQueueStatus::WaitJoin
            && self
                .invite_expires_at_ms
                .is_some_and(|deadline| now_ms < deadline)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BattlegroundState {
    /// Latest status by client queue slot. A `None` status removes its slot.
    #[serde(default)]
    pub queues: BTreeMap<u32, BattlegroundQueueState>,
    /// Latest server world-state values, keyed by the WotLK variable ID.
    #[serde(default)]
    pub world_states: BTreeMap<u32, i32>,
    #[serde(default)]
    pub map_id: Option<u32>,
    #[serde(default)]
    pub zone_id: Option<u32>,
    #[serde(default)]
    pub area_id: Option<u32>,
}

#[cfg(test)]
mod tests {
    use super::BattlegroundQueueStatus;

    #[test]
    fn known_wire_statuses_are_typed_and_unknown_values_are_retained() {
        assert_eq!(
            BattlegroundQueueStatus::from_raw(0),
            BattlegroundQueueStatus::None
        );
        assert_eq!(
            BattlegroundQueueStatus::from_raw(1),
            BattlegroundQueueStatus::WaitQueue
        );
        assert_eq!(
            BattlegroundQueueStatus::from_raw(2),
            BattlegroundQueueStatus::WaitJoin
        );
        assert_eq!(
            BattlegroundQueueStatus::from_raw(3),
            BattlegroundQueueStatus::InProgress
        );
        assert_eq!(
            BattlegroundQueueStatus::from_raw(4),
            BattlegroundQueueStatus::WaitLeave
        );
        assert_eq!(
            BattlegroundQueueStatus::from_raw(0xffff),
            BattlegroundQueueStatus::Unknown(0xffff)
        );
    }

    #[test]
    fn invitation_expires_at_observed_deadline() {
        let queue = super::BattlegroundQueueState {
            queue_slot: 0,
            battleground_type_id: Some(32),
            status: BattlegroundQueueStatus::WaitJoin,
            map_id: None,
            invite_timeout_ms: Some(10),
            invite_expires_at_ms: Some(110),
            elapsed_time_ms: None,
            auto_leave_time_ms: None,
            team_alliance: None,
        };
        assert!(queue.invitation_is_live(109));
        assert!(!queue.invitation_is_live(110));
        assert!(!queue.invitation_is_live(111));
        assert!(
            !super::BattlegroundQueueState {
                invite_expires_at_ms: None,
                ..queue.clone()
            }
            .invitation_is_live(100)
        );
        assert!(
            super::BattlegroundQueueState {
                invite_expires_at_ms: Some(120),
                ..queue
            }
            .invitation_is_live(110)
        );
    }

    #[test]
    fn unknown_status_survives_observation_serialization() {
        let observation =
            crate::ProtocolObservation::BattlegroundQueue(super::BattlegroundQueueState {
                queue_slot: 1,
                battleground_type_id: Some(32),
                status: BattlegroundQueueStatus::Unknown(99),
                map_id: None,
                invite_timeout_ms: None,
                invite_expires_at_ms: None,
                elapsed_time_ms: None,
                auto_leave_time_ms: None,
                team_alliance: None,
            });

        let encoded = serde_json::to_string(&observation).expect("serialize observation");
        let decoded: crate::ProtocolObservation =
            serde_json::from_str(&encoded).expect("deserialize observation");
        let crate::ProtocolObservation::BattlegroundQueue(queue) = decoded else {
            panic!("decoded the wrong observation variant");
        };
        assert_eq!(queue.status, BattlegroundQueueStatus::Unknown(99));
    }
}
