use crate::framing::ClientFrame;
use wow_domain::EntityId;

const SMSG_TRADE_STATUS: u32 = 0x0120;
const CMSG_CANCEL_TRADE: u32 = 0x011C;
const BEGIN_TRADE: u32 = 1;
const OPEN_WINDOW: u32 = 2;
const TRADE_CANCELED: u32 = 3;
const TRADE_ACCEPT: u32 = 4;
const TRADE_COMPLETE: u32 = 8;
const CLOSE_WINDOW: u32 = 12;

#[derive(Default)]
pub(super) enum HeadlessTrade {
    #[default]
    Idle,
    DeclineSent,
    Open,
}

impl HeadlessTrade {
    /// The configured headless runtime cannot service trade offers yet. Decline
    /// a new pending invitation rather than leaving the other player waiting.
    /// Never act on an already open window or on attended client traffic.
    pub(super) fn decline_unserviceable_proposal(
        &mut self,
        opcode: u32,
        body: &[u8],
        in_world_player: Option<EntityId>,
    ) -> Option<ClientFrame> {
        if opcode != SMSG_TRADE_STATUS {
            return None;
        }
        let (status, payload) = body.split_first_chunk::<4>()?;
        let status = u32::from_le_bytes(*status);
        match (status, payload.len()) {
            (OPEN_WINDOW, 4) | (TRADE_ACCEPT, 0) => *self = Self::Open,
            (TRADE_CANCELED | TRADE_COMPLETE, 0) | (CLOSE_WINDOW, 9) => *self = Self::Idle,
            (BEGIN_TRADE, 8) if matches!(*self, Self::Idle) => {
                let player = in_world_player?;
                let partner = u64::from_le_bytes(payload.try_into().ok()?);
                // AzerothCore sends a full ObjectGuid for a player, not a
                // packed GUID. Player high type is zero and the GUID is nonzero.
                if partner == 0 || partner >> 48 != 0 || partner == player.0 {
                    return None;
                }
                *self = Self::DeclineSent;
                return Some(ClientFrame {
                    opcode: CMSG_CANCEL_TRADE,
                    body: Vec::new(),
                });
            }
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(code: u32, payload: &[u8]) -> Vec<u8> {
        [code.to_le_bytes().as_slice(), payload].concat()
    }

    #[test]
    fn declines_a_pending_proposal_once_and_accepts_a_new_proposal_after_cancel_ack() {
        let player = Some(EntityId(7));
        let proposal = status(BEGIN_TRADE, &9_u64.to_le_bytes());
        let mut trade = HeadlessTrade::default();
        assert!(
            trade
                .decline_unserviceable_proposal(SMSG_TRADE_STATUS, &proposal, None)
                .is_none()
        );
        let decline = trade
            .decline_unserviceable_proposal(SMSG_TRADE_STATUS, &proposal, player)
            .unwrap();
        assert_eq!(decline.opcode, CMSG_CANCEL_TRADE);
        assert!(decline.body.is_empty());
        assert!(
            trade
                .decline_unserviceable_proposal(SMSG_TRADE_STATUS, &proposal, player)
                .is_none()
        );
        assert!(
            trade
                .decline_unserviceable_proposal(
                    SMSG_TRADE_STATUS,
                    &status(TRADE_CANCELED, &[]),
                    player
                )
                .is_none()
        );
        assert!(
            trade
                .decline_unserviceable_proposal(SMSG_TRADE_STATUS, &proposal, player)
                .is_some()
        );
    }

    #[test]
    fn leaves_an_open_trade_alone_and_ignores_unrelated_or_malformed_packets() {
        let player = Some(EntityId(7));
        let proposal = status(BEGIN_TRADE, &9_u64.to_le_bytes());
        let mut trade = HeadlessTrade::default();
        for (opcode, body) in [
            (0x0121, proposal.clone()),
            (SMSG_TRADE_STATUS, vec![1, 0, 0]),
            (SMSG_TRADE_STATUS, status(BEGIN_TRADE, &[0; 7])),
            (SMSG_TRADE_STATUS, status(BEGIN_TRADE, &[0; 8])),
            (SMSG_TRADE_STATUS, status(BEGIN_TRADE, &[0; 9])),
            (SMSG_TRADE_STATUS, status(BEGIN_TRADE, &7_u64.to_le_bytes())),
            (
                SMSG_TRADE_STATUS,
                status(BEGIN_TRADE, &0xF130_0000_0000_0009_u64.to_le_bytes()),
            ),
            (SMSG_TRADE_STATUS, status(99, &9_u64.to_le_bytes())),
            (SMSG_TRADE_STATUS, status(OPEN_WINDOW, &[0; 4])),
            (SMSG_TRADE_STATUS, status(TRADE_ACCEPT, &[])),
            (SMSG_TRADE_STATUS, proposal.clone()),
            (SMSG_TRADE_STATUS, status(TRADE_COMPLETE, &[])),
        ] {
            assert!(
                trade
                    .decline_unserviceable_proposal(opcode, &body, player)
                    .is_none()
            );
        }
        assert!(
            trade
                .decline_unserviceable_proposal(SMSG_TRADE_STATUS, &proposal, player)
                .is_some()
        );
    }
}
