//! Single direct flight. The supported client/transport owns normal server
//! spline completion; the worker only observes flight and grounded arrival.
use super::*;
#[derive(Clone, Copy)]
struct MenuRequest {
    queue: PendingEconomicReceipt<()>,
    skip: TaxiSkip,
    flightmaster: EntityId,
    work: QuestWorkId,
    goal: WorldPosition,
    generation: u64,
}
#[derive(Clone, Copy)]
struct Activation {
    queue: PendingEconomicReceipt<()>,
    landing: WorldPosition,
    reply_generation: u64,
    flight_generation: u64,
    origin: WorldPosition,
    interrupted_by_world_change: bool,
}
#[derive(Clone, Copy, PartialEq)]
struct TaxiSkip {
    work: QuestWorkId,
    goal: WorldPosition,
    player: WorldPosition,
    menu_generation: u64,
    money: u64,
}
#[derive(Default)]
pub(super) struct TaxiTravel {
    menu: Option<MenuRequest>,
    activation: Option<Activation>,
    skipped: Option<TaxiSkip>,
}
impl TaxiTravel {
    pub(super) fn holds_activation(&self) -> bool {
        self.activation.is_some()
    }
    pub(super) fn note_world_change(&mut self) {
        self.menu = None;
        self.skipped = None;
        if let Some(active) = self.activation.as_mut() {
            active.interrupted_by_world_change = true;
        }
    }
}
impl LaneEngine {
    pub(super) fn taxi_queue_result(&mut self, id: ActionId, accepted: bool) {
        if let Some(request) = self.taxi_travel.menu.as_mut()
            && request.queue.queue_nonwrite(&self.state, id, accepted)
            && self.state.authoritative.taxi.menu_generation == request.generation
        {
            self.taxi_travel.skipped = Some(request.skip);
            self.taxi_travel.menu = None;
        }
        let taxi = &self.state.authoritative.taxi;
        if let Some(active) = self.taxi_travel.activation.as_mut()
            && !active.interrupted_by_world_change
            && active.queue.queue_nonwrite(&self.state, id, accepted)
            && !taxi.blocks_commands()
            && taxi.reply_generation == active.reply_generation
            && taxi.flight_generation == active.flight_generation
        {
            self.taxi_travel.activation = None;
        }
    }

    pub(super) fn taxi_menu_can_replace_unstarted_search(
        &self,
        movement: &PendingMovement,
        goal: WorldPosition,
        work: QuestWorkId,
    ) -> bool {
        movement.purpose == MovementPurpose::SearchArea
            && movement.work.id == work
            && movement.destination == goal
            && movement.resume.is_none()
            && movement.resume_pending.is_none()
            && self.undispatched_stationary_movement(movement)
            && self.taxi_travel.menu.is_some_and(|menu| {
                menu.work == work
                    && menu.goal == goal
                    && menu.queue.context.matches(&self.state)
                    && menu.queue.context.receipt_matches(&self.state)
                    && self.state.authoritative.taxi.menu_generation > menu.generation
                    && self
                        .state
                        .authoritative
                        .taxi
                        .menu
                        .as_ref()
                        .is_some_and(|m| m.flightmaster == menu.flightmaster)
            })
    }

    pub(super) async fn handoff_ready_taxi(&mut self) -> bool {
        let Some(movement) = self.pending_movement.as_ref() else {
            return false;
        };
        let (goal, work) = (movement.destination, movement.work.id);
        if !self.taxi_menu_can_replace_unstarted_search(movement, goal, work)
            || !Box::pin(self.maybe_prepare_taxi(goal, work)).await
        {
            return false;
        }
        self.pending_movement = None;
        self.cancel_route_job();
        true
    }

    pub(super) fn hold_taxi_travel(&mut self) -> bool {
        let state = &self.state.authoritative;
        let taxi = &state.taxi;
        if let Some(active) = self.taxi_travel.activation {
            let completed =
                taxi.completed_generation > active.flight_generation && !taxi.blocks_commands();
            let grounded = !state.position.moving
                && state.control.mover.is_none()
                && state.transport.attached != Some(true)
                && wow_policy::travel::surface_safety(Some(state.position.flags), None)
                    != wow_policy::travel::SurfaceSafety::Unsafe
                && state
                    .session
                    .character_guid
                    .map(EntityId)
                    .and_then(|id| state.entities.0.get(&id))
                    .and_then(|e| e.unit_flags)
                    .is_some_and(|f| f & 0x0010_0000 == 0);
            let landed_at_destination = completed
                && state.position.player.is_some_and(|pos| {
                    pos.map == active.landing.map
                        && pos.point.distance(active.landing.point) <= 50.0
                });
            let activation_not_started = !taxi.blocks_commands()
                && taxi.flight_generation == active.flight_generation
                && taxi.reply_generation > active.reply_generation
                && taxi.last_reply == Some(false);
            let grounded_after_interruption = !taxi.blocks_commands()
                && state.position.provenance == wow_state::position::MovementProvenance::Server
                && state.position.player.is_some()
                && (active.interrupted_by_world_change
                    || (completed
                        && state.position.player.is_some_and(|position| {
                            position.map != active.origin.map
                                || position.point != active.origin.point
                        })));
            if grounded
                && (landed_at_destination || activation_not_started || grounded_after_interruption)
            {
                self.taxi_travel.activation = None;
            } else {
                self.pending_movement = None;
                self.cancel_route_job();
                // Until explicit rejection or grounded flight completion,
                // an unresolved activation can still own physical movement.
                self.waiting("taxi activation or transit awaiting authoritative rejection or grounded completion".into());
                return true;
            }
        }
        if taxi.blocks_commands() {
            self.pending_movement = None;
            self.cancel_route_job();
            self.waiting("server taxi flight owns movement".into());
            return true;
        }
        false
    }
    pub(super) async fn maybe_prepare_taxi(
        &mut self,
        goal: WorldPosition,
        work: QuestWorkId,
    ) -> bool {
        if !self.runtime_tuning.maintenance.auto_taxi_enabled
            || self.physical_loot_blocks_taxi()
            || self.pending_movement.as_ref().is_some_and(|movement| {
                !self.taxi_menu_can_replace_unstarted_search(movement, goal, work)
            })
            || self.pending_travel_preparation.is_some()
            || self.pending_facing.is_some()
            || self.pending_dismount.is_some()
            || self.fishing.waiting_for_bobber()
        {
            return false;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        if !self.optional_service_safe(&snapshot) || self.repair_funds_need_protection(&snapshot) {
            return false;
        }
        let Some(pos) = snapshot.state.position.player else {
            return false;
        };
        if goal.map != pos.map || pos.point.distance(goal.point) < 600.0 {
            return false;
        }
        let skip = TaxiSkip {
            work,
            goal,
            player: WorldPosition {
                orientation: 0.,
                ..pos
            },
            menu_generation: snapshot.state.taxi.menu_generation,
            money: snapshot.state.inventory.money,
        };
        if self.taxi_travel.skipped == Some(skip) {
            return false;
        }
        if let Some(request) = self.taxi_travel.menu.take()
            && request.queue.context.matches(&self.state)
            && request.queue.context.receipt_matches(&self.state)
            && request.work == work
            && request.goal == goal
            && wow_policy::taxi::can_prepare(&snapshot, request.flightmaster)
        {
            if snapshot.state.taxi.menu_generation > request.generation {
                self.taxi_travel.skipped = Some(skip);
                if let Some((source, destination)) =
                    wow_policy::taxi::select_direct(&snapshot, request.flightmaster, goal)
                    && let Some(landing) =
                        wow_infra::world_knowledge::taxi::direct_taxi_catalog().node(destination)
                {
                    let id = ActionId(self.next_action);
                    let _ = self
                        .propose_command(
                            GameplayCommand::TaxiActivate {
                                flightmaster: request.flightmaster,
                                source,
                                destination,
                                goal,
                            },
                            false,
                        )
                        .await;
                    if self.last_dispatch == DispatchOutcome::Sent {
                        self.taxi_travel.activation = Some(Activation {
                            queue: self.arm_economic_receipt(id, ()),
                            landing,
                            reply_generation: snapshot.state.taxi.reply_generation,
                            flight_generation: snapshot.state.taxi.flight_generation,
                            origin: pos,
                            interrupted_by_world_change: false,
                        });
                        return true;
                    }
                }
                return false;
            }
            // Optional menu query has no movement ownership. Keep the
            // correlation, avoid duplicate requests, and let ground work run.
            self.taxi_travel.menu = Some(request);
            return false;
        }
        if self.pending_movement.is_some() {
            return false;
        }
        let Some(flightmaster) = snapshot
            .state
            .entities
            .0
            .keys()
            .copied()
            .find(|id| wow_policy::taxi::can_prepare(&snapshot, *id))
        else {
            return false;
        };
        let id = ActionId(self.next_action);
        let _ = self
            .propose_command(GameplayCommand::TaxiMenu { flightmaster }, false)
            .await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.taxi_travel.menu = Some(MenuRequest {
                queue: self.arm_economic_receipt(id, ()),
                skip,
                flightmaster,
                work,
                goal,
                generation: snapshot.state.taxi.menu_generation,
            });
            return false;
        }
        self.taxi_travel.skipped = Some(skip);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_engine;
    use super::*;
    use wow_state::{
        AuthoritativeState,
        entities::{EntityKind, EntityState},
        taxi::TaxiMenu,
    };
    fn fixture() -> (
        LaneEngine,
        mpsc::Receiver<WorkerToProxy>,
        WorldPosition,
        EntityId,
    ) {
        let c = wow_infra::world_knowledge::taxi::direct_taxi_catalog();
        let from = c.node(2).unwrap();
        let goal = c.node(4).unwrap();
        let player = EntityId(1);
        let flightmaster = EntityId(2);
        let mut st = AuthoritativeState::default();
        st.session.in_world = true;
        st.session.character_guid = Some(player.0);
        st.position.player = Some(from);
        st.position.provenance = MovementProvenance::Server;
        st.taxi.attended = true;
        st.inventory.money = 2_000;
        st.inventory.money_authoritative = true;
        st.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                position: Some(from),
                ..Default::default()
            },
        );
        st.entities.0.insert(
            flightmaster,
            EntityState {
                id: flightmaster,
                kind: EntityKind::Unit,
                npc_flags: Some(0x2000),
                interactable: true,
                position: Some(from),
                ..Default::default()
            },
        );
        let (e, rx) = test_engine(Mission::quest(MissionId(1)), st);
        (e, rx, goal, flightmaster)
    }
    #[tokio::test]
    async fn taxi_default_off_then_menu_and_confirmed_landing() {
        for attended in [true, false] {
            let (mut engine, mut rx, goal, flightmaster) = fixture();
            engine.state.authoritative.taxi.attended = attended;
            engine.state.authoritative.taxi.headless_completion = !attended;
            let work = QuestWorkId(1);
            assert!(!engine.maybe_prepare_taxi(goal, work).await);
            assert!(rx.try_recv().is_err());
            engine.runtime_tuning.maintenance.auto_taxi_enabled = true;
            assert!(
                !engine.maybe_prepare_taxi(goal, work).await,
                "optional menu yields to movement"
            );
            assert!(
                matches!(rx.try_recv().unwrap(),WorkerToProxy::Action(action) if matches!(action.command(),GameplayCommand::TaxiMenu {flightmaster:id} if *id==flightmaster))
            );
            assert!(!engine.maybe_prepare_taxi(goal, work).await);
            assert!(
                rx.try_recv().is_err(),
                "unchanged menu request is not duplicated"
            );
            engine.state.authoritative.taxi.menu = Some(TaxiMenu {
                flightmaster,
                source: 2,
                known_nodes: vec![2, 4],
            });
            engine.state.authoritative.taxi.menu_generation = 1;
            assert!(engine.maybe_prepare_taxi(goal, work).await);
            assert!(
                matches!(rx.try_recv().unwrap(),WorkerToProxy::Action(action) if matches!(action.command(),GameplayCommand::TaxiActivate{source:2,destination:4,..}))
            );
            assert!(engine.hold_taxi_travel());
            engine.state.authoritative.taxi.observe_reply(true);
            assert!(engine.hold_taxi_travel());
            engine
                .state
                .authoritative
                .taxi
                .observe_unit_flags(0x0010_0000);
            assert!(engine.hold_taxi_travel());
            engine.state.authoritative.taxi.observe_unit_flags(0);
            assert!(
                engine.hold_taxi_travel(),
                "flag alone cannot prove position"
            );
            engine.state.authoritative.position.player = Some(goal);
            assert!(!engine.hold_taxi_travel());
        }
    }
    #[tokio::test]
    async fn taxi_activation_requires_explicit_world_interruption_or_rejection() {
        let (mut engine, mut rx, goal, flightmaster) = fixture();
        engine.runtime_tuning.maintenance.auto_taxi_enabled = true;
        let work = QuestWorkId(1);
        assert!(!engine.maybe_prepare_taxi(goal, work).await);
        let _ = rx.try_recv().unwrap();
        engine.state.authoritative.taxi.menu = Some(TaxiMenu {
            flightmaster,
            source: 2,
            known_nodes: vec![2, 4],
        });
        engine.state.authoritative.taxi.menu_generation = 1;
        assert!(engine.maybe_prepare_taxi(goal, work).await);
        let _ = rx.try_recv().unwrap();
        engine.state.authoritative.revision = engine.state.authoritative.revision.next();
        assert!(
            engine.hold_taxi_travel(),
            "unrelated revision is not flight rejection"
        );
        engine.state.authoritative.position.provenance = MovementProvenance::BotPrediction;
        engine.taxi_travel.note_world_change();
        assert!(
            engine.hold_taxi_travel(),
            "world change still needs accepted grounded evidence"
        );
        engine.state.authoritative.position.provenance =
            wow_state::position::MovementProvenance::Server;
        assert!(!engine.hold_taxi_travel());
        assert!(!engine.taxi_travel.holds_activation());
    }
    #[tokio::test]
    async fn ready_taxi_menu_can_replace_only_an_unsent_matching_search() {
        let (mut e, mut rx, goal, f) = fixture();
        e.runtime_tuning.maintenance.auto_taxi_enabled = true;
        let w = e.set_work(QuestWorkKey::TurnIn { quest: 2160 });
        e.queue_search_movement(goal.point, w.clone()).await;
        assert!(
            matches!(rx.try_recv().unwrap(),WorkerToProxy::Action(a) if matches!(a.command(),GameplayCommand::TaxiMenu{..}))
        );
        assert!(e.pending_movement.is_some());
        e.handle(LaneMessage::Observation(ProtocolObservation::TaxiMenu(
            TaxiMenu {
                flightmaster: f,
                source: 2,
                known_nodes: vec![2, 4],
            },
        )))
        .await;
        let menu =
            wow_policy::taxi::select_direct(&Snapshot::from_state(&e.state.authoritative), f, goal);
        // Movement, an uncertain physical handoff, or a changed goal must never be
        // interrupted merely because an optional menu arrived.
        e.state.authoritative.position.moving = true;
        assert!(!e.handoff_ready_taxi().await);
        e.state.authoritative.position.moving = false;
        e.queue_search_movement(goal.point, w).await;
        let next = rx.try_recv();
        assert_eq!(menu, Some((2, 4)));
        assert!(
            matches!(next,Ok(WorkerToProxy::Action(a)) if matches!(a.command(),GameplayCommand::TaxiActivate{..}))
        );
    }
    #[tokio::test]
    async fn taxi_activation_queue_result_is_action_scoped_and_not_flight_proof() {
        for accepted in [false, true] {
            let (mut e, mut rx, goal, f) = fixture();
            e.runtime_tuning.maintenance.auto_taxi_enabled = true;
            let w = QuestWorkId(1);
            assert!(!e.maybe_prepare_taxi(goal, w).await);
            rx.try_recv().unwrap();
            e.handle(LaneMessage::Observation(ProtocolObservation::TaxiMenu(
                TaxiMenu {
                    flightmaster: f,
                    source: 2,
                    known_nodes: vec![2, 4],
                },
            )))
            .await;
            assert!(e.maybe_prepare_taxi(goal, w).await);
            let WorkerToProxy::Action(a) = rx.try_recv().unwrap() else {
                panic!()
            };
            assert!(matches!(a.command(), GameplayCommand::TaxiActivate { .. }));
            e.handle(LaneMessage::DebugTransportResult {
                action: ActionId(a.id().0 + 1),
                accepted: false,
            })
            .await;
            assert!(e.hold_taxi_travel());
            if accepted {
                e.handle(LaneMessage::DebugTransportResult {
                    action: a.id(),
                    accepted: true,
                })
                .await;
            }
            e.handle(LaneMessage::DebugTransportResult {
                action: a.id(),
                accepted: false,
            })
            .await;
            let held = e.hold_taxi_travel();
            assert_eq!(held, accepted);
        }
    }
}
