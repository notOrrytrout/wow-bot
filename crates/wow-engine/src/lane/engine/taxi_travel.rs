//! Single direct flight. The supported client/transport owns normal server
//! spline completion; the worker only observes flight and grounded arrival.
use super::*;
#[derive(Clone, Copy)]
struct MenuRequest {
    flightmaster: EntityId,
    work: QuestWorkId,
    goal: WorldPosition,
    generation: u64,
}
#[derive(Clone, Copy)]
struct Activation {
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
            || self.pending_movement.is_some()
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
}
