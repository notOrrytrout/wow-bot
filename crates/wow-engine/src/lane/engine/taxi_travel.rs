//! Single direct flight. The supported client/transport owns normal server
//! spline completion; the worker only observes flight and grounded arrival.
use super::*;
#[derive(Clone, Copy)]
struct MenuRequest {
    flightmaster: EntityId,
    work: QuestWorkId,
    goal: WorldPosition,
    generation: u64,
    deadline: Instant,
}
#[derive(Clone, Copy)]
struct Activation {
    landing: WorldPosition,
    reply_generation: u64,
    flight_generation: u64,
    deadline: Instant,
    landing_deadline: Instant,
    state_revision: StateRevision,
}
#[derive(Default)]
pub(super) struct TaxiTravel {
    menu: Option<MenuRequest>,
    activation: Option<Activation>,
    skipped: Option<(QuestWorkId, WorldPosition, Instant)>,
}
impl TaxiTravel {
    pub(super) fn holds_activation(&self) -> bool {
        self.activation.is_some()
    }
}
impl LaneEngine {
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
            if grounded
                && completed
                && state.position.player.is_some_and(|pos| {
                    pos.map == active.landing.map
                        && pos.point.distance(active.landing.point) <= 50.0
                })
            {
                self.taxi_travel.activation = None;
            } else if grounded
                && !taxi.blocks_commands()
                && taxi.flight_generation == active.flight_generation
                && ((taxi.reply_generation > active.reply_generation
                    && taxi.last_reply == Some(false))
                    || (taxi.reply_generation == active.reply_generation
                        && state.revision > active.state_revision
                        && Instant::now() >= active.deadline))
            {
                self.taxi_travel.activation = None;
            } else {
                self.pending_movement = None;
                self.cancel_route_job();
                let now = Instant::now();
                let timed_out = (!taxi.in_flight
                    && now >= active.deadline
                    && taxi.flight_generation == active.flight_generation)
                    || (completed && now >= active.deadline)
                    || (now >= active.landing_deadline);
                self.waiting(if timed_out {"taxi confirmation unavailable; manual control is available, bot stays stopped until grounded landing evidence arrives".into()}else{"taxi transit awaiting authoritative landing".into()});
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
            || self.pending_movement.is_some()
            || self.pending_travel_preparation.is_some()
            || self.pending_facing.is_some()
            || self.pending_dismount.is_some()
            || self.fishing.waiting_for_bobber()
        {
            return false;
        }
        let now = Instant::now();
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
        if self
            .taxi_travel
            .skipped
            .is_some_and(|(old, target, until)| old == work && target == goal && now < until)
        {
            return false;
        }
        if let Some(request) = self.taxi_travel.menu.take() {
            if request.work == work
                && request.goal == goal
                && wow_policy::taxi::can_prepare(&snapshot, request.flightmaster)
            {
                if snapshot.state.taxi.menu_generation > request.generation {
                    self.taxi_travel.skipped = Some((work, goal, now + Duration::from_secs(60)));
                    if let Some((source, destination)) =
                        wow_policy::taxi::select_direct(&snapshot, request.flightmaster, goal)
                        && let Some(landing) =
                            wow_infra::world_knowledge::taxi::direct_taxi_catalog()
                                .node(destination)
                    {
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
                                landing,
                                reply_generation: snapshot.state.taxi.reply_generation,
                                flight_generation: snapshot.state.taxi.flight_generation,
                                deadline: now + Duration::from_secs(5),
                                landing_deadline: now + Duration::from_secs(600),
                                state_revision: snapshot.revision,
                            });
                            return true;
                        }
                    }
                    return false;
                }
                if now < request.deadline {
                    self.taxi_travel.menu = Some(request);
                    return true;
                }
                self.taxi_travel.skipped = Some((work, goal, now + Duration::from_secs(60)));
                return false;
            }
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
        let _ = self
            .propose_command(GameplayCommand::TaxiMenu { flightmaster }, false)
            .await;
        if self.last_dispatch == DispatchOutcome::Sent {
            self.taxi_travel.menu = Some(MenuRequest {
                flightmaster,
                work,
                goal,
                generation: snapshot.state.taxi.menu_generation,
                deadline: now + Duration::from_secs(3),
            });
            return true;
        }
        self.taxi_travel.skipped = Some((work, goal, now + Duration::from_secs(60)));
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
            assert!(engine.maybe_prepare_taxi(goal, work).await);
            assert!(
                matches!(rx.try_recv().unwrap(),WorkerToProxy::Action(action) if matches!(action.command(),GameplayCommand::TaxiMenu {flightmaster:id} if *id==flightmaster))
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
}
