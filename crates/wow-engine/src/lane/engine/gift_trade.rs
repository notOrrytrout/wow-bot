use super::*;
use wow_policy::economy::trade::{clear_gift_acceptable, partner_nearby};

const STOP_WAIT: Duration = Duration::from_secs(2);
const OPEN_WAIT: Duration = Duration::from_secs(3);
const WINDOW: Duration = Duration::from_secs(12);

#[derive(Default)]
pub(super) struct GiftTrade {
    opened: Option<TradeWindow>,
    responded: Option<(u64, bool)>,
    accepted: Option<u64>,
    stopping: Option<TradeStop>,
}

struct TradeWindow {
    partner: EntityId,
    deadline: Instant,
    confirmed: bool,
    stop_attempted: bool,
}

impl GiftTrade {
    pub(super) fn owns_open_window(&self, trade: &wow_state::inventory::TradeState) -> bool {
        trade.open
            && self
                .opened
                .as_ref()
                .is_some_and(|window| trade.partner == Some(window.partner))
    }
}

struct TradeStop {
    generation: u64,
    handoff: MovementHandoff,
    deadline: Instant,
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
        if trade.partner.is_some() && (!trade.open || self.gift_trade.owns_open_window(trade)) {
            let generation = trade.generation;
            self.gift_trade.opened = None;
            self.gift_trade.stopping = None;
            self.respond_gift_trade(generation, false).await;
        }
    }

    async fn respond_gift_trade(&mut self, generation: u64, open: bool) -> bool {
        if self.gift_trade.responded == Some((generation, open)) {
            return true;
        }
        self.gift_trade.responded = Some((generation, open));
        self.propose_command(GameplayCommand::TradeRespond { generation, open }, false)
            .await
    }

    pub(super) async fn tick_gift_trade(&mut self) -> Option<bool> {
        let trade = &self.state.authoritative.inventory.trade;
        let Some(partner) = trade.partner else {
            self.gift_trade = Default::default();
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
            if let Some(window) = self.gift_trade.opened.take() {
                let owned_partner = window.partner;
                if owned_partner == partner
                    && !window.confirmed
                    && Instant::now() < window.deadline
                    && eligible
                {
                    self.gift_trade.opened = Some(window);
                    return Some(true);
                }
                if owned_partner == partner && !window.confirmed {
                    let running = self.respond_gift_trade(generation, false).await;
                    return (!running).then_some(running);
                }
            }
            if self
                .gift_trade
                .responded
                .is_some_and(|(previous, _)| previous == generation)
            {
                return None;
            }
            if let Some(stop) = self.gift_trade.stopping.as_ref() {
                let current =
                    stop.generation == generation && stop.handoff.context_matches(&self.state);
                if current && eligible && Instant::now() < stop.deadline {
                    if !stop.server_stationary_observed
                        || !ready
                        || !snapshot.state.position.provenance.is_server()
                        || !stop
                            .handoff
                            .operationally_stationary(&snapshot.state.position)
                    {
                        return Some(true);
                    }
                    self.gift_trade.stopping = None;
                } else {
                    self.gift_trade.stopping = None;
                    let running = self.respond_gift_trade(generation, false).await;
                    return (!running).then_some(running);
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
                        deadline: Instant::now() + STOP_WAIT,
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
                self.gift_trade.opened = Some(TradeWindow {
                    partner,
                    deadline: Instant::now() + OPEN_WAIT,
                    confirmed: false,
                    stop_attempted: false,
                });
                self.gift_trade.accepted = None;
            }
            return (!running || self.gift_trade.opened.is_some()).then_some(running);
        }
        let window = self.gift_trade.opened.as_mut()?;
        if window.partner != partner {
            return None;
        }
        let now = Instant::now();
        if !window.confirmed {
            window.confirmed = true;
            window.deadline = now + WINDOW;
        }
        if now >= window.deadline
            || !eligible
            || !trade.our_items.is_empty()
            || trade.our_money != 0
        {
            tracing::info!(
                lane=?self.state.lane,
                reason=if now >= window.deadline { "window_timeout" } else if !eligible { "ineligible_or_out_of_range" } else { "outgoing_assets" },
                "closing owned gift trade",
            );
            self.gift_trade.opened = None;
            return Some(self.respond_gift_trade(generation, false).await);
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
            }
            return Some(true);
        }
        let acceptable = clear_gift_acceptable(&snapshot, generation, partner);
        if acceptable && self.gift_trade.accepted != Some(generation) {
            self.gift_trade.accepted = Some(generation);
            return Some(
                self.propose_command(
                    GameplayCommand::TradeAccept {
                        generation,
                        gift_only: true,
                    },
                    false,
                )
                .await,
            );
        }
        // An accepted offer may still lack capacity evidence or contain a
        // field the partner can correct. Hold the window without accepting it
        // or letting routine work move the character away.
        if trade.partner_accepted && !acceptable {
            self.waiting(
                "open gift trade is waiting for a supported offer and verified inventory capacity"
                    .into(),
            );
        }
        Some(true)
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
    async fn open_item_trade_holds_quest_and_grind_until_safe_offer_or_timeout() {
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
            let now = Instant::now();
            engine.gift_trade.opened.as_mut().unwrap().deadline = now;
            assert!(engine.tick_mission().await);
            assert!(engine.gift_trade.opened.as_ref().unwrap().deadline >= now + WINDOW);
            assert!(
                proxy.try_recv().is_err(),
                "neither accept, cancel nor resume routine work"
            );
            assert!(engine.pending_movement.is_none());

            engine.state.authoritative.position.moving = true;
            assert!(engine.tick_mission().await);
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &GameplayCommand::StopMovement));
            assert!(engine.tick_mission().await);
            assert!(proxy.try_recv().is_err(), "stop must not repeat");
            engine.state.authoritative.position.moving = false;

            assert!(engine.tick_mission().await);
            assert!(proxy.try_recv().is_err(), "no capacity evidence yet");
            engine
                .state
                .authoritative
                .inventory
                .free_slots_authoritative = true;
            engine.state.authoritative.inventory.free_slots = 1;
            assert!(engine.tick_mission().await);
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &(GameplayCommand::TradeAccept { generation: 5, gift_only: true })));
            assert!(engine.tick_mission().await);
            assert!(
                proxy.try_recv().is_err(),
                "wait for the terminal observation without resending"
            );

            engine.gift_trade.opened.as_mut().unwrap().deadline = Instant::now();
            assert!(engine.tick_mission().await);
            assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
                if action.command() == &(GameplayCommand::TradeRespond { generation: 5, open: false })));
            assert!(proxy.try_recv().is_err(), "do not move on the cancel tick");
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
        assert!(engine.gift_trade.opened.is_none());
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
        assert_eq!(engine.tick_gift_trade().await, Some(true));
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
        assert_eq!(engine.tick_gift_trade().await, None);
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 3, open: false })));

        engine.state.authoritative.inventory.trade.generation = 4;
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
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &GameplayCommand::StopMovement));
        assert!(engine.pending_movement.is_none());
        assert_eq!(engine.tick_gift_trade().await, Some(true));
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
        assert_eq!(engine.tick_gift_trade().await, Some(true));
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
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 4, open: true })));
    }
}
