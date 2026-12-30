use super::*;
use wow_policy::economy::trade::{clear_gift_acceptable, partner_nearby};

#[derive(Default)]
pub(super) struct GiftTrade {
    opened: Option<TradeWindow>,
    responded: Option<PendingEconomicReceipt<(u64, EntityId, bool)>>,
    accepted: Option<PendingEconomicReceipt<(u64, EntityId)>>,
    accepted_offer: Option<GiftOfferEvidence>,
    rejected: Option<(u64, EntityId, EconomicReceiptContext)>,
    stopping: Option<TradeStop>,
}

#[derive(Clone, PartialEq, Eq)]
struct GiftOfferEvidence {
    partner: EntityId,
    their_items: BTreeMap<u32, u32>,
    their_money: u64,
    our_items: BTreeMap<u32, u32>,
    our_money: u64,
    nontraded: bool,
}
impl GiftOfferEvidence {
    fn observed(trade: &wow_state::inventory::TradeState, partner: EntityId) -> Self {
        Self {
            partner,
            their_items: trade.their_items.clone(),
            their_money: trade.their_money,
            our_items: trade.our_items.clone(),
            our_money: trade.our_money,
            nontraded: trade.nontraded_item,
        }
    }
}

struct TradeWindow {
    partner: EntityId,
    opening_generation: u64,
    opening_action: ActionId,
    context: EconomicReceiptContext,
    closing_requested: bool,
    confirmed: bool,
    stop_attempted: bool,
}

impl GiftTrade {
    /// Keep physical pending receipts through a semantic mission replacement.
    /// The old context cannot authorise new accepts; exact server closure can retire it.
    pub(super) fn reset_for_new_mission(&mut self) {
        self.stopping = None;
        self.rejected = None;
    }

    pub(super) fn observe_trade(&mut self, trade: &wow_state::inventory::TradeState) {
        if trade.partner.is_none() && trade.generation != 0 {
            *self = Self::default();
        } else if self.opened.as_ref().is_some_and(|window| {
            trade.generation > window.opening_generation
                && (trade.partner != Some(window.partner)
                    || (!trade.open && (window.confirmed || window.closing_requested)))
        }) {
            self.opened = None;
            self.responded = None;
            self.accepted = None;
            self.accepted_offer = None;
            self.rejected = None;
        }
    }

    pub(super) fn owns_open_window(
        &self,
        trade: &wow_state::inventory::TradeState,
        state: &LaneState,
    ) -> bool {
        trade.open
            && self.opened.as_ref().is_some_and(|window| {
                trade.partner == Some(window.partner)
                    && trade.generation >= window.opening_generation
                    && window.context.matches(state)
            })
    }
}

struct TradeStop {
    generation: u64,
    handoff: MovementHandoff,
    server_stationary_observed: bool,
}

impl LaneEngine {
    pub(super) fn observe_gift_trade_motion(&mut self) {
        if let Some(stop) = self.gift_trade.stopping.as_mut()
            && stop.handoff.context_matches(&self.state)
            && self.state.authoritative.control.mover.is_none()
        {
            let pos = &self.state.authoritative.position;
            stop.server_stationary_observed =
                pos.provenance.is_server() && stop.handoff.operationally_stationary(pos);
        }
    }

    pub(super) async fn cancel_owned_gift_trade(&mut self) {
        let trade = &self.state.authoritative.inventory.trade;
        if let Some(partner) = trade.partner {
            let generation = trade.generation;
            if self.gift_trade.owns_open_window(trade, &self.state) {
                let _ = self.request_owned_gift_cancel(generation, partner).await;
            } else if !trade.open {
                self.gift_trade.stopping = None;
                self.respond_gift_trade(generation, false).await;
            }
        }
    }

    fn gift_retry_blocked(&self, generation: u64, partner: EntityId) -> bool {
        self.gift_trade.rejected.is_some_and(|(g, p, context)| {
            g == generation && p == partner && context.matches(&self.state)
        })
    }

    async fn respond_gift_trade(&mut self, generation: u64, open: bool) -> bool {
        let trade = &self.state.authoritative.inventory.trade;
        let Some(partner) = trade.partner.filter(|_| trade.generation == generation) else {
            return true;
        };
        self.last_dispatch = DispatchOutcome::Rejected;
        if self
            .gift_trade
            .responded
            .is_some_and(|receipt| receipt.payload == (generation, partner, open))
            || self.gift_retry_blocked(generation, partner)
        {
            return true;
        }
        let action = ActionId(self.next_action);
        let running = self
            .propose_command(GameplayCommand::TradeRespond { generation, open }, false)
            .await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.gift_trade.responded =
                Some(self.arm_economic_receipt(action, (generation, partner, open)));
        } else if running && self.last_dispatch == DispatchOutcome::Rejected {
            self.gift_trade.rejected = Some((
                generation,
                partner,
                EconomicReceiptContext::capture(&self.state),
            ));
        }
        running
    }

    async fn request_owned_gift_cancel(&mut self, generation: u64, partner: EntityId) -> bool {
        let Some(window) = self.gift_trade.opened.as_mut() else {
            return true;
        };
        self.last_dispatch = DispatchOutcome::Rejected;
        window.closing_requested = true;
        if self
            .gift_trade
            .responded
            .is_some_and(|receipt| receipt.payload.1 == partner && !receipt.payload.2)
        {
            return true;
        }
        if window.partner != partner || !window.context.matches(&self.state) {
            return true;
        }
        self.respond_gift_trade(generation, false).await
    }

    pub(super) fn gift_trade_transport_rejected(&mut self, action: ActionId) {
        let trade = &self.state.authoritative.inventory.trade;
        if let Some(receipt) = self.gift_trade.responded
            && receipt.action == action
            && trade.generation == receipt.payload.0
            && trade.partner == Some(receipt.payload.1)
        {
            self.gift_trade.responded = None;
            self.gift_trade.rejected =
                Some((receipt.payload.0, receipt.payload.1, receipt.context));
            if receipt.payload.2
                && !trade.open
                && self
                    .gift_trade
                    .opened
                    .as_ref()
                    .is_some_and(|window| window.opening_action == action && !window.confirmed)
            {
                self.gift_trade.opened = None;
            }
        }
        if let Some(receipt) = self.gift_trade.accepted
            && receipt.action == action
            && trade.generation == receipt.payload.0
            && trade.partner == Some(receipt.payload.1)
        {
            self.gift_trade.accepted = None;
            self.gift_trade.accepted_offer = None;
            self.gift_trade.rejected =
                Some((receipt.payload.0, receipt.payload.1, receipt.context));
        }
    }

    pub(super) async fn tick_gift_trade(&mut self) -> Option<bool> {
        let trade = &self.state.authoritative.inventory.trade;
        let Some(partner) = trade.partner else {
            if trade.generation != 0 {
                self.gift_trade.observe_trade(trade);
            }
            return None;
        };
        let (generation, open) = (trade.generation, trade.open);
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let eligible = partner_nearby(&snapshot, partner)
            && snapshot.state.control.mover.is_none()
            && snapshot.state.transport.attached != Some(true)
            && self.player_is_on_foot();
        let ready = eligible
            && !snapshot.state.position.moving
            && self.pending_movement.is_none()
            && !snapshot
                .state
                .active_casts
                .get(&EntityId(snapshot.state.session.character_guid?))
                .is_some_and(|cast| cast.ends_at_ms > Millis::wall_clock_now().0);
        if !open {
            if let Some(running) = self.service_owned_stop().await {
                return Some(running);
            }
            if let Some(window) = self.gift_trade.opened.as_ref()
                && window.partner == partner
                && !window.confirmed
            {
                if window.context.matches(&self.state) && !eligible {
                    let running = self.request_owned_gift_cancel(generation, partner).await;
                    return (!running || self.last_dispatch == DispatchOutcome::Sent)
                        .then_some(running);
                }
                self.waiting("gift trade opening result pending".into());
                return None;
            }
            if self.gift_trade.responded.is_some_and(|receipt| {
                receipt.payload.0 == generation && receipt.payload.1 == partner
            }) {
                return None;
            }
            if let Some(stop) = self.gift_trade.stopping.as_ref() {
                let current =
                    stop.generation == generation && stop.handoff.context_matches(&self.state);
                if current && eligible {
                    if self.pending_owned_stop.is_some()
                        || !stop.server_stationary_observed
                        || !ready
                        || !snapshot.state.position.provenance.is_server()
                        || !stop
                            .handoff
                            .operationally_stationary(&snapshot.state.position)
                    {
                        return None;
                    }
                    self.gift_trade.stopping = None;
                } else {
                    self.gift_trade.stopping = None;
                    let running = self.respond_gift_trade(generation, false).await;
                    return (!running || self.last_dispatch == DispatchOutcome::Sent)
                        .then_some(running);
                }
            } else if eligible
                && self.pending_movement.as_ref().is_some_and(|movement| {
                    movement.runtime.epoch == self.state.movement_epoch
                        && movement.resume_origin == PlanOrigin::SystemPolicy
                        && movement.transport.is_none()
                        && movement.airborne_hold.is_none()
                        && matches!(
                            movement.purpose,
                            MovementPurpose::SearchArea
                                | MovementPurpose::LocalExploration
                                | MovementPurpose::FrostmaneExploration
                                | MovementPurpose::EmptyQuestField(_)
                                | MovementPurpose::EmptyQuestHub
                                | MovementPurpose::ApproachGroundedTarget
                        )
                })
            {
                let handoff = self
                    .stop_active_movement_for_handoff("gift trade needs stationary player")
                    .await;
                if handoff.stop_queued() {
                    self.gift_trade.stopping = Some(TradeStop {
                        generation,
                        handoff,
                        server_stationary_observed: false,
                    });
                    return Some(true);
                }
                if !handoff.driver_alive() {
                    return Some(false);
                }
            }
            let running = self.respond_gift_trade(generation, ready).await;
            if ready && self.last_dispatch == DispatchOutcome::Sent {
                let receipt = self
                    .gift_trade
                    .responded
                    .expect("actual sent gift-open response");
                self.gift_trade.opened = Some(TradeWindow {
                    partner,
                    opening_generation: generation,
                    opening_action: receipt.action,
                    context: receipt.context,
                    closing_requested: false,
                    confirmed: false,
                    stop_attempted: false,
                });
                self.gift_trade.accepted = None;
                self.gift_trade.accepted_offer = None;
            }
            return (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running);
        }
        if !self.gift_trade.owns_open_window(trade, &self.state) {
            return None;
        }
        let window = self.gift_trade.opened.as_mut()?;
        if window.closing_requested {
            let running = self.request_owned_gift_cancel(generation, partner).await;
            return (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running);
        }
        if !window.confirmed {
            window.confirmed = true;
        }
        if !eligible || !trade.our_items.is_empty() || trade.our_money != 0 {
            tracing::info!(
                lane=?self.state.lane,
                reason=if !eligible { "ineligible_or_out_of_range" } else { "outgoing_assets" },
                "closing owned gift trade",
            );
            let running = self.request_owned_gift_cancel(generation, partner).await;
            return (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running);
        }
        if !ready {
            if !window.stop_attempted
                && (snapshot.state.position.moving || self.pending_movement.is_some())
            {
                window.stop_attempted = true;
                let running = if self.pending_movement.is_some() {
                    self.stop_active_movement_for_handoff("open gift trade needs stationary player")
                        .await
                        .driver_alive()
                } else {
                    self.propose_recovery(GameplayCommand::StopMovement).await
                };
                if !running {
                    return Some(false);
                }
                return Some(true);
            }
            return None;
        }
        let acceptable = clear_gift_acceptable(&snapshot, generation, partner);
        let offer_evidence = GiftOfferEvidence::observed(&snapshot.state.inventory.trade, partner);
        if acceptable
            && self.gift_trade.accepted_offer.as_ref() != Some(&offer_evidence)
            && !self
                .gift_trade
                .accepted
                .is_some_and(|receipt| receipt.payload == (generation, partner))
            && !self.gift_retry_blocked(generation, partner)
        {
            let action = ActionId(self.next_action);
            self.last_dispatch = DispatchOutcome::Rejected;
            let running = self
                .propose_command(
                    GameplayCommand::TradeAccept {
                        generation,
                        gift_only: true,
                    },
                    false,
                )
                .await;
            if self.last_dispatch == DispatchOutcome::Sent {
                self.gift_trade.accepted =
                    Some(self.arm_economic_receipt(action, (generation, partner)));
                self.gift_trade.accepted_offer = Some(offer_evidence);
            } else if running && self.last_dispatch == DispatchOutcome::Rejected {
                self.gift_trade.rejected = Some((
                    generation,
                    partner,
                    EconomicReceiptContext::capture(&self.state),
                ));
            }
            return (!running || self.last_dispatch == DispatchOutcome::Sent).then_some(running);
        }
        // An accepted offer may still lack capacity evidence or contain a
        // field the partner can correct. Retain its physical receipt, but
        // defer this task and let the scheduler select other eligible work.
        if trade.partner_accepted && !acceptable {
            self.waiting(
                "open gift trade is waiting for a supported offer and verified inventory capacity"
                    .into(),
            );
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_engine;
    use super::*;
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
    };

    fn gift_stop_written(
        engine: &LaneEngine,
        action: ActionId,
        position: WorldPosition,
        client_time: u32,
    ) -> LaneMessage {
        let mover = engine
            .authoritative_player_id()
            .expect("current gift player");
        LaneMessage::Observation(ProtocolObservation::MovementPrediction(Box::new(
            LocalMovementPrediction {
                source: MovementProvenance::BotPrediction,
                owner: engine.state.ownership,
                epoch: engine.state.movement_epoch,
                mover,
                client_time,
                observation: ProtocolObservation::StopWritten {
                    action,
                    mover,
                    position,
                    flags: 0,
                    client_time,
                },
            },
        )))
    }

    fn gift_fixture() -> (AuthoritativeState, WorldPosition) {
        let player = EntityId(1);
        let partner = EntityId(2);
        let pos = WorldPosition {
            map: 0,
            point: Vec3::new(0., 0., 0.),
            orientation: 0.,
        };
        let mut authoritative = AuthoritativeState::default();
        authoritative.session.in_world = true;
        authoritative.session.character_guid = Some(player.0);
        authoritative.position.player = Some(pos);
        for id in [player, partner] {
            authoritative.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Player,
                    health: Some((100, 100)),
                    unit_flags: Some(0),
                    mount_display_id: Some(0),
                    position: Some(pos),
                    ..Default::default()
                },
            );
        }
        authoritative.inventory.trade.partner = Some(partner);
        authoritative.inventory.trade.generation = 1;
        authoritative.inventory.money_authoritative = true;
        (authoritative, pos)
    }

    #[tokio::test]
    async fn open_item_trade_defers_until_safe_offer_and_never_repeats_unresolved_accept() {
        for mission in [
            Mission::quest(MissionId(1)),
            Mission::grind(MissionId(2), "Wolf"),
        ] {
            let (authoritative, _) = gift_fixture();
            let (mut engine, mut proxy) = test_engine(mission, authoritative);
            assert!(engine.tick_mission().await);
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &(GameplayCommand::TradeRespond { generation: 1, open: true })));

            // The owner accepted an item offer before we had a usable capacity observation.
            let trade = &mut engine.state.authoritative.inventory.trade;
            trade.open = true;
            trade.generation = 5;
            trade.offer_authoritative = true;
            trade.partner_accepted = true;
            trade.their_items.insert(42, 1);
            assert_eq!(engine.tick_gift_trade().await, None);
            assert!(engine.gift_trade.opened.as_ref().unwrap().confirmed);
            assert!(
                proxy.try_recv().is_err(),
                "no unsafe gift action; scheduler may choose other work"
            );
            assert!(engine.pending_movement.is_none());

            engine.state.authoritative.position.client_time = 10;
            engine.state.authoritative.position.provenance = MovementProvenance::Server;
            engine.state.authoritative.position.moving = true;
            assert!(engine.tick_mission().await);
            let WorkerToProxy::Action(stop) = proxy.try_recv().expect("actual gift stop") else {
                panic!("expected stop action");
            };
            assert_eq!(stop.command(), &GameplayCommand::StopMovement);
            assert!(engine.tick_mission().await);
            assert!(proxy.try_recv().is_err(), "stop must not repeat");
            let position = engine.state.authoritative.position.player.unwrap();
            assert!(
                engine
                    .handle(gift_stop_written(&engine, stop.id(), position, 11))
                    .await
            );

            assert_eq!(engine.tick_gift_trade().await, None);
            assert!(
                proxy.try_recv().is_err(),
                "no gift accept without capacity evidence"
            );
            engine
                .state
                .authoritative
                .inventory
                .free_slots_authoritative = true;
            engine.state.authoritative.inventory.free_slots = 1;
            assert!(engine.tick_mission().await);
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &(GameplayCommand::TradeAccept { generation: 5, gift_only: true })));
            assert_eq!(engine.tick_gift_trade().await, None);
            assert!(
                proxy.try_recv().is_err(),
                "defer awaiting the terminal observation without resending"
            );

            assert_eq!(engine.tick_gift_trade().await, None);
            assert!(
                proxy.try_recv().is_err(),
                "no retry or cancel inferred from silence"
            );
            engine.cancel_owned_gift_trade().await;
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &(GameplayCommand::TradeRespond { generation: 5, open: false })));
            assert_eq!(engine.tick_gift_trade().await, None);
        }
    }

    #[tokio::test]
    async fn real_combat_still_interrupts_owned_window() {
        let (authoritative, _) = gift_fixture();
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), authoritative);
        assert!(engine.tick_mission().await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 1, open: true })));
        let trade = &mut engine.state.authoritative.inventory.trade;
        trade.open = true;
        trade.generation = 2;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .unit_flags = Some(0x80000);
        assert!(engine.tick_mission().await);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 2, open: false })));
        assert!(
            engine
                .gift_trade
                .opened
                .as_ref()
                .is_some_and(|window| window.closing_requested)
        );
    }

    #[tokio::test]
    async fn gift_trade_receipts_require_actual_sent_and_current_exact_rejection() {
        let (authoritative, _) = gift_fixture();
        let (mut engine, mut out) = test_engine(Mission::quest(MissionId(1)), authoritative);
        engine.state.pause.insert(PauseReasons::OPERATOR);
        let _ = engine.tick_gift_trade().await;
        assert!(engine.gift_trade.responded.is_none());
        assert!(engine.gift_trade.opened.is_none());
        assert!(out.try_recv().is_err());
        engine.state.pause.remove(PauseReasons::OPERATOR);
        engine.gift_trade.rejected = None;
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(
            matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::TradeRespond { generation: 1, open: true })
        );
        let opening = engine.gift_trade.responded.unwrap();
        assert!(
            engine
                .handle(LaneMessage::DebugTransportResult {
                    action: ActionId(opening.action.0 + 1),
                    accepted: false
                })
                .await
        );
        assert!(engine.gift_trade.opened.is_some());
        assert!(
            engine
                .handle(LaneMessage::DebugTransportResult {
                    action: opening.action,
                    accepted: false
                })
                .await
        );
        assert!(engine.gift_trade.responded.is_none());
        assert!(engine.gift_trade.opened.is_none());
        engine.gift_trade.rejected = None;
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(
            matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::TradeRespond { generation: 1, open: true })
        );
        let trade = &mut engine.state.authoritative.inventory.trade;
        trade.open = true;
        trade.generation = 2;
        trade.offer_authoritative = true;
        trade.their_money = 10;
        trade.partner_accepted = true;
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(
            matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::TradeAccept { generation: 2, gift_only: true })
        );
        assert!(engine.gift_trade.accepted.is_some());
        engine.cancel_owned_gift_trade().await;
        assert!(
            matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::TradeRespond { generation: 2, open: false })
        );
        let cancelling = engine.gift_trade.responded.unwrap();
        assert!(
            engine.gift_trade.opened.is_some(),
            "transport submission is not closure"
        );
        assert!(
            engine
                .handle(LaneMessage::DebugTransportResult {
                    action: cancelling.action,
                    accepted: false
                })
                .await
        );
        assert!(engine.gift_trade.responded.is_none());
        assert!(
            engine.gift_trade.opened.is_some(),
            "definite rejection does not discard owned cancellation scope"
        );
        engine.gift_trade.rejected = None;
        engine.cancel_owned_gift_trade().await;
        assert!(
            matches!(out.try_recv(), Ok(WorkerToProxy::Action(action)) if action.command() == &GameplayCommand::TradeRespond { generation: 2, open: false })
        );
    }

    #[tokio::test]
    async fn manual_takeover_preserves_pending_gift_receipts_until_server_window_closes() {
        for accept_first in [false, true] {
            let (authoritative, _) = gift_fixture();
            let (mut engine, mut out) = test_engine(Mission::idle(), authoritative);
            assert_eq!(engine.tick_gift_trade().await, Some(true));
            let WorkerToProxy::Action(open) = out.try_recv().unwrap() else {
                panic!("expected open request");
            };
            assert_eq!(
                open.command(),
                &GameplayCommand::TradeRespond {
                    generation: 1,
                    open: true
                }
            );
            let mut accept_action = None;
            if accept_first {
                let mut trade = engine.state.authoritative.inventory.trade.clone();
                trade.open = true;
                trade.generation = 2;
                trade.offer_authoritative = true;
                trade.their_money = 10;
                trade.partner_accepted = true;
                assert!(
                    engine
                        .handle(LaneMessage::Observation(ProtocolObservation::Trade(trade)))
                        .await
                );
                assert_eq!(engine.tick_gift_trade().await, Some(true));
                let WorkerToProxy::Action(accept) = out.try_recv().unwrap() else {
                    panic!("expected accept request");
                };
                assert_eq!(
                    accept.command(),
                    &GameplayCommand::TradeAccept {
                        generation: 2,
                        gift_only: true
                    }
                );
                accept_action = Some(accept.id());
            }
            let original = engine.gift_trade.responded.unwrap().action;
            let generation = engine.state.ownership.next();
            let movement = engine.state.movement_epoch.next();
            for bot_allowed in [false, true] {
                assert!(
                    engine
                        .handle(LaneMessage::Ownership {
                            generation,
                            movement,
                            bot_allowed,
                            world_transfer_held: false,
                        })
                        .await
                );
                assert!(
                    out.try_recv().is_err(),
                    "authority change must not send a new trade request"
                );
                assert_eq!(engine.gift_trade.responded.unwrap().action, original);
                assert_eq!(
                    engine.gift_trade.accepted.map(|receipt| receipt.action),
                    accept_action
                );
            }
            assert_eq!(engine.tick_gift_trade().await, None);
            assert!(
                out.try_recv().is_err(),
                "same unresolved window cannot re-open or re-accept"
            );
            let closed = wow_state::inventory::TradeState {
                generation: 3,
                ..Default::default()
            };
            assert!(
                engine
                    .handle(LaneMessage::Observation(ProtocolObservation::Trade(closed)))
                    .await
            );
            assert!(engine.gift_trade.responded.is_none());
            assert!(engine.gift_trade.accepted.is_none());
            let request = wow_state::inventory::TradeState {
                partner: Some(EntityId(2)),
                generation: 4,
                ..Default::default()
            };
            assert!(
                engine
                    .handle(LaneMessage::Observation(ProtocolObservation::Trade(
                        request
                    )))
                    .await
            );
            assert_eq!(engine.tick_gift_trade().await, Some(true));
            assert!(matches!(out.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &GameplayCommand::TradeRespond { generation: 4, open: true }));
        }
    }

    #[tokio::test]
    async fn never_cancel_open_trade_without_current_owned_gift_window() {
        let (mut authoritative, _) = gift_fixture();
        authoritative.inventory.trade.open = true;
        let (mut engine, mut out) = test_engine(Mission::quest(MissionId(1)), authoritative);
        engine.cancel_owned_gift_trade().await;
        assert_eq!(engine.tick_gift_trade().await, None);
        assert!(out.try_recv().is_err());
    }

    #[tokio::test]
    async fn opens_then_accepts_only_owned_fresh_gift_or_declines_when_moving() {
        let (authoritative, pos) = gift_fixture();
        let (mut engine, mut proxy) = test_engine(Mission::idle(), authoritative);
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 1, open: true })));
        let trade = &mut engine.state.authoritative.inventory.trade;
        trade.open = true;
        trade.generation = 2;
        trade.offer_authoritative = true;
        trade.their_money = 10;
        assert_eq!(engine.tick_gift_trade().await, None);
        assert!(proxy.try_recv().is_err());
        engine.state.authoritative.inventory.trade.partner_accepted = true;
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeAccept { generation: 2, gift_only: true })));
        engine.cancel_owned_gift_trade().await;
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 2, open: false })));
        let trade = &mut engine.state.authoritative.inventory.trade;
        trade.open = false;
        trade.generation = 3;
        engine.state.authoritative.position.moving = true;
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 3, open: false })));

        engine.state.authoritative.inventory.trade.generation = 4;
        engine.state.mission.permissions.insert(PermissionSet::MOVE);
        engine.state.authoritative.position.client_time = 12;
        engine.state.authoritative.position.provenance = MovementProvenance::Server;
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 55,
            objective: 0,
            destination: pos,
        });
        engine.queue_movement(
            Vec3::new(20., 0., 0.),
            2.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        assert!(engine.pending_movement.is_some(), "authorized active route");
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        let WorkerToProxy::Action(stop) = proxy.try_recv().expect("actual route stop") else {
            panic!("expected stop action");
        };
        assert_eq!(stop.command(), &GameplayCommand::StopMovement);
        assert!(engine.pending_movement.is_none());
        assert_eq!(engine.tick_gift_trade().await, None);
        assert!(
            proxy.try_recv().is_err(),
            "no duplicate stop or premature open"
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::PlayerPosition {
                        position: pos,
                        moving: false,
                        flags: 0,
                        client_time: 11,
                    }
                ))
                .await
        );
        assert_eq!(engine.tick_gift_trade().await, None);
        assert!(
            proxy.try_recv().is_err(),
            "stale server position must not open gift trade"
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::PlayerPosition {
                        position: pos,
                        moving: false,
                        flags: 0,
                        client_time: 13,
                    }
                ))
                .await
        );
        assert_eq!(engine.tick_gift_trade().await, None);
        assert!(
            proxy.try_recv().is_err(),
            "server pose before exact stop write cannot release the queued stop"
        );
        assert!(
            engine
                .handle(gift_stop_written(&engine, stop.id(), pos, 14))
                .await
        );
        assert_eq!(engine.tick_gift_trade().await, None);
        assert!(
            proxy.try_recv().is_err(),
            "new gift opening still requires authoritative stationary evidence"
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::PlayerPosition {
                        position: pos,
                        moving: false,
                        flags: 0,
                        client_time: 15,
                    }
                ))
                .await
        );
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 4, open: true })));
    }
}
