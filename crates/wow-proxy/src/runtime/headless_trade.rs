//! Stock AzerothCore trade handling for the configured headless connection only.
use std::{collections::BTreeMap, time::Duration};

use crate::framing::ClientFrame;
use tokio::time::Instant;
use wow_domain::{EntityId, GameplayCommand};
use wow_state::inventory::TradeState;

const SMSG_TRADE_STATUS: u32 = 0x0120;
const SMSG_TRADE_STATUS_EXTENDED: u32 = 0x0121;
const CMSG_BEGIN_TRADE: u32 = 0x0117;
const CMSG_ACCEPT_TRADE: u32 = 0x011A;
const CMSG_CANCEL_TRADE: u32 = 0x011C;
const BEGIN_TRADE: u32 = 1;
const OPEN_WINDOW: u32 = 2;
const TRADE_CANCELED: u32 = 3;
const TRADE_ACCEPT: u32 = 4;
const BACK_TO_TRADE: u32 = 7;
const TRADE_COMPLETE: u32 = 8;
const CLOSE_WINDOW: u32 = 12;
const PROPOSAL_TIMEOUT: Duration = Duration::from_secs(5);
const OPENING_TIMEOUT: Duration = Duration::from_secs(3);
const CLOSING_TIMEOUT: Duration = Duration::from_secs(3);
const OFFERS_PER_SIDE: usize = 7;
const SIDE_HEADER: usize = 21;
const SLOT_LEN: usize = 73;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    Pending(Instant),
    Opening(Instant),
    Open,
    Closing(Instant),
    Quarantined,
    Unowned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Response {
    Open,
    Decline,
    Accept,
}

#[derive(Debug, PartialEq, Eq)]
struct Side {
    partner: bool,
    index: u32,
    copper: u32,
    items: BTreeMap<u32, u32>,
    unsupported: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TradeScope {
    pub player: EntityId,
    pub world: u64,
    pub owner: wow_domain::OwnershipGeneration,
    pub epoch: wow_domain::MovementEpoch,
}

impl TradeScope {
    pub(super) fn current(
        owner: crate::ownership::OwnershipSnapshot,
        world: u64,
        player: Option<EntityId>,
        ready: bool,
    ) -> Option<Self> {
        (ready
            && owner.attended_control == crate::ownership::AttendedControlState::Unattended
            && owner.permits(crate::ownership::ClientKind::Bot))
        .then(|| {
            Some(Self {
                player: player?,
                world,
                owner: owner.generation,
                epoch: owner.movement_epoch,
            })
        })
        .flatten()
    }
}

#[derive(Default)]
pub(super) struct HeadlessTrade {
    scope: Option<TradeScope>,
    phase: Phase,
    state: TradeState,
    partner_index: Option<u32>,
    own_index: Option<u32>,
    own_unsafe: bool,
    partner_unsafe: bool,
    own_uncertain: bool,
    accept_sent: bool,
}

impl HeadlessTrade {
    /// Retire only local ownership. Never publish a server-close claim on a
    /// world/owner fence, nor authorize an old generation in the new scope.
    pub(super) fn sync_scope(&mut self, scope: Option<TradeScope>) {
        if self.scope != scope {
            self.scope = scope;
            self.reset(Phase::Idle);
        }
    }

    pub(super) fn expire_closing(&mut self, now: Instant) -> bool {
        if matches!(self.phase, Phase::Closing(deadline) if now >= deadline) {
            self.phase = Phase::Quarantined;
            true
        } else {
            false
        }
    }

    pub(super) fn transition_pending(&self) -> bool {
        self.deadline().is_some() || matches!(self.phase, Phase::Quarantined)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Pending(deadline) | Phase::Opening(deadline) | Phase::Closing(deadline) => {
                Some(deadline)
            }
            _ => None,
        }
    }

    pub(super) fn decline_on_timeout(&self) -> Option<ClientFrame> {
        if matches!(self.phase, Phase::Pending(deadline) | Phase::Opening(deadline) if Instant::now() >= deadline)
        {
            Some(frame(CMSG_CANCEL_TRADE, Vec::new()))
        } else {
            None
        }
    }

    fn touch(&mut self) -> TradeState {
        self.state.generation = self.state.generation.wrapping_add(1).max(1);
        self.state.clone()
    }

    fn reset(&mut self, phase: Phase) -> TradeState {
        self.phase = phase;
        self.state = TradeState {
            generation: self.state.generation,
            ..Default::default()
        };
        self.partner_index = None;
        self.own_index = None;
        self.own_unsafe = false;
        self.partner_unsafe = false;
        self.own_uncertain = false;
        self.accept_sent = false;
        self.touch()
    }

    pub(super) fn observe(
        &mut self,
        opcode: u32,
        body: &[u8],
        in_world_player: Option<EntityId>,
    ) -> Option<TradeState> {
        let player = in_world_player?;
        if self.scope.is_some_and(|scope| scope.player != player) {
            return None;
        }
        if opcode == SMSG_TRADE_STATUS_EXTENDED && self.phase == Phase::Open {
            return match decode_side(body) {
                Some(side) => self.apply_side(side),
                None => {
                    // Unknown or malformed packets cannot leave old evidence
                    // sufficient to accept; wait for a new partner snapshot.
                    if body.first() != Some(&1) {
                        self.own_uncertain = true;
                    }
                    self.clear_partner_authority();
                    Some(self.touch())
                }
            };
        }
        if opcode != SMSG_TRADE_STATUS {
            return None;
        }
        let (status, payload) = body.split_first_chunk::<4>()?;
        match (u32::from_le_bytes(*status), payload.len()) {
            (BEGIN_TRADE, 8)
                if matches!(
                    self.phase,
                    Phase::Idle | Phase::Closing(_) | Phase::Quarantined
                ) =>
            {
                let partner = EntityId(u64::from_le_bytes(payload.try_into().ok()?));
                if partner.0 as u32 == 0 || partner.0 >> 48 != 0 || partner == player {
                    return None;
                }
                // Ordered server replacement is new proposal evidence, not
                // evidence that the old gift or cancel completed.
                self.reset(Phase::Pending(Instant::now() + PROPOSAL_TIMEOUT));
                self.state.partner = Some(partner);
                Some(self.state.clone())
            }
            (OPEN_WINDOW, 4) if payload == [0; 4] => {
                if matches!(self.phase, Phase::Opening(_)) {
                    self.phase = Phase::Open;
                    self.state.open = true;
                    Some(self.touch())
                } else if !matches!(
                    self.phase,
                    Phase::Open | Phase::Closing(_) | Phase::Quarantined
                ) {
                    // Never take over a window we didn't explicitly open.
                    Some(self.reset(Phase::Unowned))
                } else {
                    None
                }
            }
            (TRADE_ACCEPT, 0)
                if self.phase == Phase::Open
                    && self.state.offer_authoritative
                    && !self.state.partner_accepted =>
            {
                self.state.partner_accepted = true;
                Some(self.touch())
            }
            (BACK_TO_TRADE, 0) if self.phase == Phase::Open => {
                self.state.partner_accepted = false;
                self.accept_sent = false;
                Some(self.touch())
            }
            (CLOSE_WINDOW, 9) if self.phase == Phase::Open => {
                // Some stock errors ask the UI to close without deleting the
                // server-side transaction. Keep our lease; the worker can cancel.
                self.clear_partner_authority();
                Some(self.touch())
            }
            (TRADE_CANCELED | TRADE_COMPLETE, 0) if self.phase != Phase::Idle => {
                Some(self.reset(Phase::Idle))
            }
            _ => None,
        }
    }

    fn clear_partner_authority(&mut self) {
        self.state.offer_authoritative = false;
        self.state.partner_accepted = false;
        self.accept_sent = false;
    }

    fn apply_side(&mut self, side: Side) -> Option<TradeState> {
        let old_index = if side.partner {
            self.partner_index
        } else {
            self.own_index
        };
        if old_index.is_some_and(|prior| side.index.wrapping_sub(prior) >= 1 << 31) {
            self.clear_partner_authority();
            if !side.partner {
                self.own_uncertain = true;
            }
            return Some(self.touch());
        }
        self.state.partner_accepted = false;
        self.accept_sent = false;
        if side.partner {
            self.partner_index = Some(side.index);
            self.state.their_money = u64::from(side.copper);
            self.state.their_items = side.items;
            self.partner_unsafe = side.unsupported;
        } else {
            self.own_index = Some(side.index);
            self.state.our_money = u64::from(side.copper);
            self.state.our_items = side.items;
            self.own_unsafe = side.unsupported;
            self.own_uncertain = false;
        }
        self.state.nontraded_item = self.own_unsafe || self.partner_unsafe;
        // The headless socket opened an incoming session and never sends
        // any setter, so its own initial offer is authoritatively empty.
        // A malformed own-side update revokes that knowledge.
        self.state.offer_authoritative = !self.own_uncertain
            && if side.partner {
                true
            } else {
                self.state.offer_authoritative
            };
        Some(self.touch())
    }

    pub(super) fn prepare(&self, command: &GameplayCommand) -> Option<(ClientFrame, Response)> {
        match *command {
            GameplayCommand::TradeRespond {
                generation,
                open: true,
            } if generation == self.state.generation && matches!(self.phase, Phase::Pending(_)) => {
                Some((frame(CMSG_BEGIN_TRADE, Vec::new()), Response::Open))
            }
            GameplayCommand::TradeRespond {
                generation,
                open: false,
            } if generation == self.state.generation
                && matches!(
                    self.phase,
                    Phase::Pending(_) | Phase::Opening(_) | Phase::Open
                ) =>
            {
                Some((frame(CMSG_CANCEL_TRADE, Vec::new()), Response::Decline))
            }
            GameplayCommand::TradeAccept {
                generation,
                gift_only: true,
            } if generation == self.state.generation
                && self.phase == Phase::Open
                && !self.accept_sent
                && self.state.offer_authoritative
                && self.state.partner_accepted
                && !self.state.nontraded_item
                && self.state.our_money == 0
                && self.state.our_items.is_empty()
                && (self.state.their_money != 0 || !self.state.their_items.is_empty()) =>
            {
                // The server rejects acceptance if the partner changed their
                // offer between our last read and this write.
                let index = self.partner_index?;
                Some((
                    frame(CMSG_ACCEPT_TRADE, index.to_le_bytes().to_vec()),
                    Response::Accept,
                ))
            }
            _ => None,
        }
    }

    pub(super) fn sent(&mut self, response: Response) {
        match response {
            Response::Open => self.phase = Phase::Opening(Instant::now() + OPENING_TIMEOUT),
            Response::Decline => self.phase = Phase::Closing(Instant::now() + CLOSING_TIMEOUT),
            Response::Accept => self.accept_sent = true,
        }
    }
}

// The ordinary headless transport must not mutate the offer behind the
// leased, single-entry gift handler, including via a raw operator packet.
pub(super) const fn is_trade_client_opcode(opcode: u32) -> bool {
    matches!(opcode, 0x0116..=0x011F)
}

fn frame(opcode: u32, body: Vec<u8>) -> ClientFrame {
    ClientFrame { opcode, body }
}

fn decode_side(body: &[u8]) -> Option<Side> {
    if body.len() != SIDE_HEADER + OFFERS_PER_SIDE * SLOT_LEN || body.get(1..5)? != [0; 4] {
        return None;
    }
    let partner = match body[0] {
        0 => false,
        1 => true,
        _ => return None,
    };
    let word = |offset| {
        Some(u32::from_le_bytes(
            body.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let index = word(9)?;
    let copper = word(13)?;
    let mut unsupported = word(17)? != 0;
    let mut items = BTreeMap::<u32, u32>::new();
    for (slot, record) in body[SIDE_HEADER..].chunks_exact(SLOT_LEN).enumerate() {
        if usize::from(record[0]) != slot {
            return None;
        }
        let field = |from| {
            Some(u32::from_le_bytes(
                record.get(from..from + 4)?.try_into().ok()?,
            ))
        };
        let item = field(1)?;
        let count = field(9)?;
        if item == 0 {
            if record[1..].iter().any(|value| *value != 0) {
                return None;
            }
            continue;
        }
        let wrapped = field(13)?;
        if count == 0 || wrapped > 1 {
            return None;
        }
        if slot == OFFERS_PER_SIDE - 1 || wrapped == 1 {
            unsupported = true;
        } else {
            let total = items.entry(item).or_default();
            *total = total.checked_add(count)?;
        }
    }
    Some(Side {
        partner,
        index,
        copper,
        items,
        unsupported,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(code: u32, payload: &[u8]) -> Vec<u8> {
        [code.to_le_bytes().as_slice(), payload].concat()
    }

    fn receive(trade: &mut HeadlessTrade, code: u32, payload: &[u8]) -> Option<TradeState> {
        trade.observe(SMSG_TRADE_STATUS, &status(code, payload), Some(EntityId(7)))
    }

    fn side(
        partner: u8,
        index: u32,
        copper: u32,
        spell: u32,
        items: &[(usize, u32, u32)],
    ) -> Vec<u8> {
        let mut body = vec![0; SIDE_HEADER + OFFERS_PER_SIDE * SLOT_LEN];
        body[0] = partner;
        body[9..13].copy_from_slice(&index.to_le_bytes());
        body[13..17].copy_from_slice(&copper.to_le_bytes());
        body[17..21].copy_from_slice(&spell.to_le_bytes());
        for (index, record) in body[SIDE_HEADER..].chunks_exact_mut(SLOT_LEN).enumerate() {
            record[0] = index as u8;
            if let Some((_, entry, count)) = items.iter().find(|(i, ..)| *i == index) {
                record[1..5].copy_from_slice(&entry.to_le_bytes());
                record[9..13].copy_from_slice(&count.to_le_bytes());
            }
        }
        body
    }

    fn update(trade: &mut HeadlessTrade, body: &[u8]) -> TradeState {
        trade
            .observe(SMSG_TRADE_STATUS_EXTENDED, body, Some(EntityId(7)))
            .unwrap()
    }

    fn opened() -> HeadlessTrade {
        let mut trade = HeadlessTrade::default();
        let pending = receive(&mut trade, BEGIN_TRADE, &9_u64.to_le_bytes()).unwrap();
        assert_eq!(pending.partner, Some(EntityId(9)));
        assert!(!pending.open);
        assert!(!pending.offer_authoritative);
        assert!(
            trade
                .prepare(&GameplayCommand::TradeRespond {
                    generation: pending.generation - 1,
                    open: true
                })
                .is_none()
        );
        let (packet, response) = trade
            .prepare(&GameplayCommand::TradeRespond {
                generation: pending.generation,
                open: true,
            })
            .unwrap();
        assert_eq!(packet.opcode, CMSG_BEGIN_TRADE);
        assert!(packet.body.is_empty());
        trade.sent(response);
        assert!(
            trade
                .prepare(&GameplayCommand::TradeRespond {
                    generation: pending.generation,
                    open: true
                })
                .is_none()
        );
        let open = receive(&mut trade, OPEN_WINDOW, &[0; 4]).unwrap();
        assert!(open.open);
        assert_ne!(open.generation, pending.generation);
        assert!(trade.deadline().is_none());
        trade
    }

    fn accept(state: &TradeState) -> GameplayCommand {
        GameplayCommand::TradeAccept {
            generation: state.generation,
            gift_only: true,
        }
    }

    #[test]
    fn gift_requires_partner_update_and_confirmation_and_echoes_server_offer_index() {
        let mut trade = opened();
        assert!(receive(&mut trade, TRADE_ACCEPT, &[]).is_none());
        let offer = update(&mut trade, &side(1, 22, 14, 0, &[(0, 100, 1), (4, 100, 4)]));
        assert!(offer.offer_authoritative);
        assert_eq!(offer.their_items.get(&100), Some(&5));
        assert_eq!(offer.their_money, 14);
        assert!(!offer.partner_accepted);
        assert!(trade.prepare(&accept(&offer)).is_none());
        let confirmed = receive(&mut trade, TRADE_ACCEPT, &[]).unwrap();
        assert!(trade.prepare(&accept(&offer)).is_none());
        let (packet, response) = trade.prepare(&accept(&confirmed)).unwrap();
        assert_eq!(packet.opcode, CMSG_ACCEPT_TRADE);
        assert_eq!(packet.body, 22_u32.to_le_bytes());
        trade.sent(response);
        assert!(trade.prepare(&accept(&confirmed)).is_none());
        let finished = receive(&mut trade, TRADE_COMPLETE, &[]).unwrap();
        assert!(finished.partner.is_none());
        assert!(!finished.open);
    }

    #[test]
    fn changed_offer_revokes_acceptance_and_any_own_assets_block_gift_acceptance() {
        let mut trade = opened();
        update(&mut trade, &side(1, 1, 15, 0, &[]));
        let accepted = receive(&mut trade, TRADE_ACCEPT, &[]).unwrap();
        let revised = update(&mut trade, &side(1, 2, 10, 0, &[]));
        assert!(!revised.partner_accepted);
        assert!(trade.prepare(&accept(&accepted)).is_none());
        assert!(trade.prepare(&accept(&revised)).is_none());
        let own = update(&mut trade, &side(0, 5, 1, 0, &[(1, 22, 1)]));
        assert_eq!(own.our_money, 1);
        assert_eq!(own.our_items.get(&22), Some(&1));
        let confirmed = receive(&mut trade, TRADE_ACCEPT, &[]).unwrap();
        assert!(trade.prepare(&accept(&confirmed)).is_none());
        let invalid = update(&mut trade, &side(1, 1, 15, 0, &[])); // outdated index
        assert!(!invalid.offer_authoritative);
        assert!(receive(&mut trade, TRADE_ACCEPT, &[]).is_none());
    }

    #[test]
    fn malformed_and_unsupported_slots_and_spells_cannot_be_accepted() {
        let mut trade = opened();
        let gift = side(1, 15, 5, 0, &[]);
        update(&mut trade, &gift);
        let accepted = receive(&mut trade, TRADE_ACCEPT, &[]).unwrap();
        let invalid = update(&mut trade, &gift[..gift.len() - 1]);
        assert!(!invalid.offer_authoritative);
        assert!(trade.prepare(&accept(&accepted)).is_none());
        assert!(receive(&mut trade, TRADE_ACCEPT, &[]).is_none());
        for offer in [side(1, 16, 5, 0, &[(6, 22, 1)]), side(1, 17, 5, 10, &[])] {
            let offered = update(&mut trade, &offer);
            assert!(offered.nontraded_item);
            let confirmed = receive(&mut trade, TRADE_ACCEPT, &[]).unwrap();
            assert!(trade.prepare(&accept(&confirmed)).is_none());
        }
        let mut wrapped = side(1, 18, 5, 0, &[(0, 22, 1)]);
        wrapped[SIDE_HEADER + 13] = 1;
        assert!(update(&mut trade, &wrapped).nontraded_item);
    }

    #[test]
    fn generic_headless_encoder_cannot_send_any_stock_trade_command() {
        assert!((0x0116..=0x011F).all(is_trade_client_opcode));
        assert!(!is_trade_client_opcode(0x0115));
        assert!(!is_trade_client_opcode(SMSG_TRADE_STATUS));
    }

    #[test]
    fn pending_timeout_never_cancels_an_unowned_open_window() {
        let mut trade = HeadlessTrade::default();
        assert!(receive(&mut trade, BEGIN_TRADE, &[0; 8]).is_none());
        assert!(receive(&mut trade, BEGIN_TRADE, &7_u64.to_le_bytes()).is_none());
        assert!(
            trade
                .observe(
                    SMSG_TRADE_STATUS,
                    &status(BEGIN_TRADE, &9_u64.to_le_bytes()),
                    None
                )
                .is_none()
        );
        assert!(receive(&mut trade, BEGIN_TRADE, &9_u64.to_le_bytes()).is_some());
        trade.phase = Phase::Pending(Instant::now() - Duration::from_millis(1));
        assert_eq!(
            trade.decline_on_timeout().unwrap().opcode,
            CMSG_CANCEL_TRADE
        );
        let state = receive(&mut trade, OPEN_WINDOW, &[0; 4]).unwrap();
        assert!(state.partner.is_none());
        assert!(trade.decline_on_timeout().is_none());
        assert!(
            trade
                .prepare(&GameplayCommand::TradeRespond {
                    generation: state.generation,
                    open: false
                })
                .is_none()
        );
        assert!(receive(&mut trade, BEGIN_TRADE, &9_u64.to_le_bytes()).is_none());
    }

    #[test]
    fn closing_trade_accepts_ordered_replacement_without_claiming_old_completion() {
        let mut trade = opened();
        update(&mut trade, &side(1, 22, 14, 0, &[(0, 100, 1)]));
        receive(&mut trade, TRADE_ACCEPT, &[]).unwrap();
        let generation = trade.state.generation;
        let (_, response) = trade
            .prepare(&GameplayCommand::TradeRespond {
                generation,
                open: false,
            })
            .unwrap();
        assert_eq!(response, Response::Decline);
        trade.sent(response);
        assert!(
            trade
                .prepare(&GameplayCommand::TradeRespond {
                    generation,
                    open: false
                })
                .is_none()
        );
        assert!(
            trade
                .prepare(&GameplayCommand::TradeAccept {
                    generation,
                    gift_only: true
                })
                .is_none()
        );
        assert!(
            trade.decline_on_timeout().is_none(),
            "no duplicate uncertain cancel"
        );
        assert!(
            receive(&mut trade, BEGIN_TRADE, &7_u64.to_le_bytes()).is_none(),
            "self invite is invalid"
        );
        assert!(
            receive(&mut trade, BEGIN_TRADE, &[0; 8]).is_none(),
            "invalid partner"
        );
        let deadline = trade.deadline().expect("bounded closing");
        assert!(trade.expire_closing(deadline));
        assert!(trade.deadline().is_none());
        assert_eq!(trade.state.generation, generation);
        assert!(trade.state.open, "timeout is not server close evidence");
        assert!(!trade.expire_closing(deadline));
        let replacement = receive(&mut trade, BEGIN_TRADE, &11_u64.to_le_bytes())
            .expect("ordered valid new server proposal supersedes unresolved closing");
        assert!(replacement.generation > generation);
        assert_eq!(replacement.partner, Some(EntityId(11)));
        assert!(!replacement.open);
        assert!(!replacement.offer_authoritative);
        assert!(!replacement.partner_accepted);
        assert!(replacement.their_items.is_empty() && replacement.our_items.is_empty());
        assert!(
            trade
                .prepare(&GameplayCommand::TradeRespond {
                    generation,
                    open: true
                })
                .is_none()
        );
        assert!(
            trade
                .prepare(&GameplayCommand::TradeRespond {
                    generation: replacement.generation,
                    open: true
                })
                .is_some()
        );
    }

    #[test]
    fn trade_packets_without_current_world_player_cannot_advance_owned_window() {
        let mut trade = HeadlessTrade::default();
        let pending = receive(&mut trade, BEGIN_TRADE, &9_u64.to_le_bytes()).unwrap();
        let (_, response) = trade
            .prepare(&GameplayCommand::TradeRespond {
                generation: pending.generation,
                open: true,
            })
            .unwrap();
        trade.sent(response);
        assert!(
            trade
                .observe(SMSG_TRADE_STATUS, &status(OPEN_WINDOW, &[0; 4]), None)
                .is_none(),
            "unscoped packet cannot open prior world trade"
        );
        assert!(!trade.state.open);
        assert!(!trade.state.offer_authoritative);
        assert_eq!(trade.state.generation, pending.generation);
    }

    #[test]
    fn world_or_owner_fence_invalidates_local_trade_generation_without_cancel() {
        let mut trade = HeadlessTrade::default();
        let scope = TradeScope {
            player: EntityId(7),
            world: 1,
            owner: wow_domain::OwnershipGeneration(2),
            epoch: wow_domain::MovementEpoch(3),
        };
        trade.sync_scope(Some(scope));
        let initial = receive(&mut trade, BEGIN_TRADE, &9_u64.to_le_bytes()).unwrap();
        let stale = GameplayCommand::TradeRespond {
            generation: initial.generation,
            open: false,
        };
        assert!(trade.prepare(&stale).is_some());
        trade.sync_scope(None);
        assert!(trade.deadline().is_none());
        assert!(trade.prepare(&stale).is_none());
        trade.sync_scope(Some(TradeScope { world: 2, ..scope }));
        assert!(trade.prepare(&stale).is_none());
        let current = receive(&mut trade, BEGIN_TRADE, &11_u64.to_le_bytes()).unwrap();
        assert!(current.generation > initial.generation);
        assert!(trade.prepare(&stale).is_none());
        // Untagged terminal is ordered server evidence only; it can retire
        // current local proposal, never claim a gift or dispatch a cancel.
        assert!(
            receive(&mut trade, TRADE_CANCELED, &[])
                .unwrap()
                .partner
                .is_none()
        );
        assert!(
            trade
                .prepare(&GameplayCommand::TradeRespond {
                    generation: current.generation,
                    open: true
                })
                .is_none()
        );
    }

    #[test]
    fn stock_ui_close_error_revokes_gift_but_owned_window_is_still_cancelable() {
        let mut trade = opened();
        update(&mut trade, &side(1, 1, 5, 0, &[]));
        let accepted = receive(&mut trade, TRADE_ACCEPT, &[]).unwrap();
        let after_error = receive(&mut trade, CLOSE_WINDOW, &[0; 9]).unwrap();
        assert!(after_error.open);
        assert!(!after_error.offer_authoritative);
        assert!(trade.prepare(&accept(&accepted)).is_none());
        let (packet, response) = trade
            .prepare(&GameplayCommand::TradeRespond {
                generation: after_error.generation,
                open: false,
            })
            .unwrap();
        assert_eq!(packet.opcode, CMSG_CANCEL_TRADE);
        trade.sent(response);
        assert!(
            receive(&mut trade, TRADE_CANCELED, &[])
                .unwrap()
                .partner
                .is_none()
        );
    }
}
