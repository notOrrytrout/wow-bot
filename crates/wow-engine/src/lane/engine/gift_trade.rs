use super::*;
use wow_policy::economy::trade::{clear_gift_acceptable, partner_nearby};

const STOP_WAIT: Duration = Duration::from_secs(2);
const WINDOW: Duration = Duration::from_secs(12);

#[derive(Default)]
pub(super) struct GiftTrade {
    opened: Option<(EntityId, Instant)>,
    responded: Option<(u64, bool)>,
    accepted: Option<u64>,
    stopping: Option<TradeStop>,
}

struct TradeStop {
    generation: u64,
    epoch: MovementEpoch,
    deadline: Instant,
    stationary: bool,
}

impl LaneEngine {
    pub(super) fn observe_gift_trade_motion(&mut self, moving: bool) {
        if let Some(stop) = self.gift_trade.stopping.as_mut()
            && stop.epoch == self.state.movement_epoch
            && self.state.authoritative.control.mover.is_none()
        {
            stop.stationary = !moving;
        }
    }

    pub(super) async fn cancel_owned_gift_trade(&mut self) {
        let trade = &self.state.authoritative.inventory.trade;
        if trade.partner.is_some()
            && (!trade.open
                || self
                    .gift_trade
                    .opened
                    .is_some_and(|(partner, _)| trade.partner == Some(partner)))
        {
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
            && self.player_is_on_foot()
            && !snapshot
                .state
                .active_casts
                .get(&EntityId(snapshot.state.session.character_guid?))
                .is_some_and(|cast| cast.ends_at_ms > Millis::wall_clock_now().0);
        let ready = eligible && !snapshot.state.position.moving && self.pending_movement.is_none();
        if !open {
            if let Some((owned_partner, deadline)) = self.gift_trade.opened {
                if owned_partner == partner && Instant::now() < deadline && ready {
                    return Some(true);
                }
                self.gift_trade.opened = None;
                if owned_partner == partner {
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
                    stop.generation == generation && stop.epoch == self.state.movement_epoch;
                if current && eligible && Instant::now() < stop.deadline {
                    if !stop.stationary || !ready {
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
                        )
                })
            {
                self.stop_active_movement_for_handoff("gift trade needs stationary player")
                    .await;
                if self.last_dispatch == DispatchOutcome::Sent {
                    self.gift_trade.stopping = Some(TradeStop {
                        generation,
                        epoch: self.state.movement_epoch,
                        deadline: Instant::now() + STOP_WAIT,
                        stationary: false,
                    });
                    return Some(true);
                }
                if self.last_dispatch == DispatchOutcome::TransportClosed {
                    return Some(false);
                }
            }
            let running = self.respond_gift_trade(generation, ready).await;
            if ready && self.last_dispatch == DispatchOutcome::Sent {
                self.gift_trade.opened = Some((partner, Instant::now() + WINDOW));
                self.gift_trade.accepted = None;
            }
            return (!running || self.gift_trade.opened.is_some()).then_some(running);
        }
        let (owned_partner, deadline) = self.gift_trade.opened?;
        if owned_partner != partner {
            return None;
        }
        if Instant::now() >= deadline
            || !ready
            || trade.nontraded_item
            || !trade.our_items.is_empty()
            || trade.our_money != 0
        {
            self.gift_trade.opened = None;
            let running = self.respond_gift_trade(generation, false).await;
            return (!running).then_some(running);
        }
        if clear_gift_acceptable(&snapshot, generation, partner)
            && self.gift_trade.accepted != Some(generation)
        {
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
        if trade.offer_authoritative
            && trade.partner_accepted
            && !clear_gift_acceptable(&snapshot, generation, partner)
        {
            self.gift_trade.opened = None;
            let running = self.respond_gift_trade(generation, false).await;
            return (!running).then_some(running);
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

    #[tokio::test]
    async fn opens_then_accepts_only_owned_fresh_gift_or_declines_when_moving() {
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
                    mount_display_id: Some(0),
                    position: Some(pos),
                    ..Default::default()
                },
            );
        }
        authoritative.inventory.trade.partner = Some(partner);
        authoritative.inventory.trade.generation = 1;
        authoritative.inventory.money_authoritative = true;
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
                        client_time: 1,
                    }
                ))
                .await
        );
        assert_eq!(engine.tick_gift_trade().await, Some(true));
        assert!(matches!(proxy.try_recv(), Ok(WorkerToProxy::Action(action))
            if action.command() == &(GameplayCommand::TradeRespond { generation: 4, open: true })));
    }
}
