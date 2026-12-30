//! Shared transport travel, independent of the type of platform.
use super::*;
use crate::movement::transport::TransportPhase;
use wow_navigation::transports::AuthoredTransportLeg;

#[derive(Clone, Copy, Debug)]
pub(super) struct ActiveTransportLeg {
    pub(super) entry: u32,
    pub(super) traversal: crate::movement::transport::TransportTraversal,
    pub(super) progress: crate::movement::transport::TransportProgress,
    pub(super) started_at: Instant,
    pub(super) observation_revision: Option<StateRevision>,
}

/// Only semantic destination and validated leg survive a server world fence.
/// A new movement ID and epoch are allocated after the confirmed world change;
/// no old path, target GUID, resume action, or movement evidence is reused.
#[derive(Clone, Debug)]
pub(super) struct SuspendedTransportIntent {
    character: u64,
    destination: WorldPosition,
    acceptable_range: f32,
    work: QuestWorkRuntime,
    purpose: MovementPurpose,
    origin: PlanOrigin,
    leg: ActiveTransportLeg,
}

impl LaneEngine {
    pub(super) fn transport_passenger_hold(&self, movement: Option<&PendingMovement>) -> bool {
        let attached = self.state.authoritative.transport.attached;
        attached == Some(true)
            || (attached != Some(false)
                && movement.is_some_and(|movement| {
                    movement
                        .transport
                        .is_some_and(|leg| leg.progress.phase == TransportPhase::Riding)
                }))
    }

    pub(super) fn suspend_transport_for_world_change(&mut self) {
        let state = &self.state.authoritative;
        let Some(movement) = self.pending_movement.as_ref() else {
            return;
        };
        let Some(leg) = movement.transport else {
            return;
        };
        let Some(character) = state.session.character_guid else {
            return;
        };
        if state.control.mover.is_some()
            || leg.traversal.boarding_point.map == leg.traversal.exit_point.map
            || !state
                .transport
                .has_authoritative_attachment(leg.traversal.transport)
            || !state
                .position
                .player
                .is_some_and(|position| position.map == leg.traversal.boarding_point.map)
        {
            return;
        }
        self.suspended_transport = Some(SuspendedTransportIntent {
            character,
            destination: movement.destination,
            acceptable_range: movement.acceptable_range,
            work: movement.work.clone(),
            purpose: movement.purpose,
            origin: movement.resume_origin,
            leg,
        });
    }

    pub(super) fn resume_transport_after_world_change(
        &mut self,
        character: u64,
        position: WorldPosition,
    ) {
        let Some(mut intent) = self.suspended_transport.take() else {
            return;
        };
        if !self.world_transfer_held
            || character != intent.character
            || self.state.authoritative.session.character_guid != Some(character)
            || !self.state.authoritative.session.in_world
            || position.map != intent.leg.traversal.exit_point.map
            || !position.point.is_finite()
        {
            return;
        }
        // World change invalidates all previous attachment and movement data.
        // Keep the selected leg's identity and actual phase; wait for
        // new passenger evidence before allowing a grounded step.
        intent.leg.progress.phase = crate::movement::transport::TransportPhase::Riding;
        intent.leg.observation_revision = None;
        self.queue_world_movement(
            intent.destination,
            intent.acceptable_range,
            None,
            intent.origin,
            intent.work,
            intent.purpose,
        );
        if let Some(movement) = self.pending_movement.as_mut() {
            movement.transport = Some(intent.leg);
        }
    }

    pub(super) fn local_transport_leg(
        &self,
        movement: &PendingMovement,
        player: WorldPosition,
        mover: Option<EntityId>,
    ) -> Option<(u32, AuthoredTransportLeg)> {
        let passenger = self.state.authoritative.transport.attached == Some(true);
        if !passenger
            && movement.transport.is_none()
            && mover.is_none()
            && matches!(
                movement.purpose,
                MovementPurpose::SearchArea
                    | MovementPurpose::GroupFollow(_)
                    | MovementPurpose::ApproachGroundedTarget
                    | MovementPurpose::EmptyQuestHub
                    | MovementPurpose::RepairVendor
                    | MovementPurpose::RepairFundingVendor
                    | MovementPurpose::ClassTrainer
                    | MovementPurpose::ClassTrainingVendor
                    | MovementPurpose::ProfessionTrainer
                    | MovementPurpose::Banker
                    | MovementPurpose::Mailbox
            )
            && player.map == movement.destination.map
        {
            self.transport_routes
                .as_ref()
                .and_then(|routes| routes.same_map_leg(player, movement.destination))
                .map(|(entry, leg)| (entry, leg.clone()))
        } else {
            None
        }
    }

    pub(super) async fn tick_transport_leg(
        &mut self,
        mut movement: PendingMovement,
        player: WorldPosition,
        mover: Option<EntityId>,
        local_leg: Option<(u32, AuthoredTransportLeg)>,
    ) -> bool {
        let passenger = self.state.authoritative.transport.attached == Some(true);
        use crate::movement::transport::{
            TransportAction, TransportEvidence, TransportPhase, TransportProgress,
            TransportTraversal, advance_transport_with_evidence,
        };
        let Some(routes) = self.transport_routes.as_ref() else {
            return self
                .abandon_transport(
                    &movement,
                    format!(
                        "transport travel from map {} to map {} has no validated transport catalog",
                        player.map, movement.destination.map
                    ),
                )
                .await;
        };
        if mover.is_some() {
            return self
                .abandon_transport(
                    &movement,
                    "controlled mover cannot use a player transport leg".into(),
                )
                .await;
        }
        if movement.transport.is_none() {
            let state = &self.state.authoritative;
            let attached = state
                .transport
                .transport
                .filter(|&id| state.transport.has_authoritative_attachment(id))
                .and_then(|id| {
                    let entity = state.entities.0.get(&id)?;
                    (entity.transport_source.is_some()).then_some((id, entity.entry))
                });
            let selected_leg = if passenger {
                attached.and_then(|(_, entry)| {
                    // A new passenger intent on the origin map first uses
                    // its actual direct leg. On the destination map the
                    // unique incoming exit is enough to recover the stop.
                    routes
                        .leg_for_maps(entry, player.map, movement.destination.map)
                        .filter(|leg| leg.boarding.map != leg.exit.map)
                        .or_else(|| routes.passenger_exit(entry, movement.destination))
                        .cloned()
                        .map(|leg| (entry, leg))
                })
            } else if let Some(leg) = local_leg {
                Some(leg)
            } else {
                routes
                    .route_for_positions(player, movement.destination)
                    .and_then(|route| route.into_iter().next())
            };
            let Some((entry, leg)) = selected_leg else {
                let reason = if passenger {
                    "no unique authored exit for the observed passenger; not issuing ground movement".to_owned()
                } else {
                    format!(
                        "no validated leg route connects map {} to map {}",
                        player.map, movement.destination.map
                    )
                };
                return self.abandon_transport(&movement, reason).await;
            };
            let transport = attached
                .filter(|(_, attached_entry)| *attached_entry == entry)
                .map(|(id, _)| id)
                .or_else(|| {
                    nearest_visible_transport(&state.entities.0, entry, player.map, player.point)
                })
                .unwrap_or(EntityId(0));
            self.cancel_route_job();
            if let Some(controller) = &self.movement_controller {
                controller.clear_route();
            }
            movement.runtime.route = None;
            movement.runtime.waypoint = 0;
            movement.transport = Some(ActiveTransportLeg {
                entry,
                traversal: TransportTraversal {
                    transport,
                    boarding_point: leg.boarding,
                    exit_point: leg.exit,
                    proximity: 3.5,
                    max_vertical_delta: 3.0,
                    max_observations: u16::MAX,
                },
                progress: TransportProgress::default(),
                started_at: Instant::now(),
                observation_revision: None,
            });
        }
        let mut leg = movement.transport.expect("transport traversal selected");
        let state = &self.state.authoritative;
        // A leg survives a map transition, but its runtime platform identity
        // may only be refreshed from the matching observed passenger/GO.
        let matched_transport = state
            .transport
            .transport
            .filter(|&id| state.transport.has_authoritative_attachment(id))
            .and_then(|id| state.entities.0.get(&id))
            .filter(|entity| entity.entry == leg.entry && entity.transport_source.is_some())
            .map(|entity| entity.id);
        if let Some(id) = matched_transport {
            if matches!(
                leg.progress.phase,
                TransportPhase::ApproachBoardingPoint | TransportPhase::AwaitBoarding
            ) || leg.traversal.transport == EntityId(0)
                || (leg.progress.phase == TransportPhase::Riding
                    && player.map == leg.traversal.exit_point.map
                    && leg.traversal.boarding_point.map != leg.traversal.exit_point.map)
            {
                leg.traversal.transport = id;
            }
        } else if leg.traversal.transport == EntityId(0)
            && !passenger
            && leg.progress.phase != TransportPhase::Riding
            && let Some(id) =
                nearest_visible_transport(&state.entities.0, leg.entry, player.map, player.point)
        {
            leg.traversal.transport = id;
        }
        let awaiting_passenger =
            leg.progress.phase == TransportPhase::Riding && state.transport.attached != Some(false);
        if awaiting_passenger
            && leg.traversal.boarding_point.map != leg.traversal.exit_point.map
            && player.map == leg.traversal.exit_point.map
            && state.transport.attached == Some(true)
            && state.transport.transport.is_some_and(|id| {
                id != leg.traversal.transport
                    && state.entities.0.get(&id).is_none_or(|entity| {
                        entity.entry == 0
                            || (entity.entry == leg.entry && entity.transport_source.is_none())
                    })
            })
        {
            self.waiting("waiting for the destination-world transport identity".into());
            movement.transport = Some(leg);
            self.pending_movement = Some(movement);
            return true;
        }
        let fresh_observation = self.transport_observation_revision.is_some()
            && self.transport_observation_revision != leg.observation_revision;
        leg.observation_revision = self.transport_observation_revision;
        // A GO base position/path clock is not a verified deck contact or
        // safe crossing. Only supply boarding/exit evidence when their
        // live stop geometry and normal movement capability are proven.
        let evidence = TransportEvidence {
            fresh_observation,
            ..Default::default()
        };
        let progress = leg.progress;
        let step = advance_transport_with_evidence(
            leg.traversal,
            progress,
            Some(player),
            &state.transport,
            evidence,
        );
        if progress.phase != step.progress.phase {
            self.diagnostic(DiagnosticStream::Navigation, "transport_phase_changed", serde_json::json!({
                "movement_id":movement.runtime.id.0, "from":format!("{:?}", progress.phase),
                "to":format!("{:?}", step.progress.phase), "map":player.map, "destination_map":movement.destination.map,
                "leg_elapsed_ms":leg.started_at.elapsed().as_millis(),
            }));
        }
        leg.progress = step.progress;
        movement.transport = Some(leg);
        match step.action {
            TransportAction::MoveToBoardingPoint | TransportAction::MoveToExitPoint => {
                let waypoint = if step.action == TransportAction::MoveToBoardingPoint {
                    leg.traversal.boarding_point
                } else {
                    leg.traversal.exit_point
                };
                let next = self
                    .movement_controller
                    .as_ref()
                    .and_then(|controller| {
                        controller
                            .next_step_with_3d_arrival(
                                player,
                                waypoint.point,
                                1.0,
                                wow_navigation::LocomotionMode::Ground,
                                true,
                            )
                            .ok()
                            .flatten()
                    })
                    .map(|step| step.next);
                if let Some(next) = next {
                    if !self
                        .ground_route_risk(&movement, wow_navigation::LocomotionMode::Ground)
                        .allows_step(player, next)
                    {
                        return self
                            .defer_ground_effect_route(
                                movement,
                                "ground_effect_transport_approach_rejected",
                            )
                            .await;
                    }
                    movement.last_step = Some(Instant::now());
                    self.pending_movement = Some(movement);
                    return self
                        .propose_command(GameplayCommand::MoveTo(next), false)
                        .await;
                }
                // Reject this exact unavailable candidate immediately; the
                // original mission remains available for re-grounding.
                if !passenger && !awaiting_passenger {
                    return self
                        .abandon_transport(
                            &movement,
                            "transport waypoint deferred: no safe local navigation step".into(),
                        )
                        .await;
                }
                self.waiting(
                    "transport passenger has no verified safe local navigation step".into(),
                );
            }
            // Active transfers require verified platform contacts and normal
            // passenger movement capability; neither is inferred here.
            TransportAction::BoardTransport | TransportAction::DisembarkTransport => {
                self.waiting(
                    "transport crossing awaits verified platform movement capability".into(),
                );
            }
            TransportAction::WaitForBoarding => {
                if !passenger && !awaiting_passenger && state.transport.attached == Some(false) {
                    return self
                        .abandon_transport(
                            &movement,
                            "transport boarding deferred: no verified boarding step".into(),
                        )
                        .await;
                }
                self.waiting("waiting for authoritative transport attachment identity".into());
            }
            TransportAction::WaitForRide => self.waiting(
                "riding transport; waiting for authoritative detachment at the authored exit"
                    .into(),
            ),
            TransportAction::Complete => {
                movement.transport = None;
                movement.retry.started_at = Instant::now();
                movement.retry.last_progress_at = Instant::now();
                if player.map != movement.destination.map {
                    self.waiting("transport leg completed; selecting the next validated leg toward the travel goal".into());
                }
            }
            TransportAction::Blocked => {
                return self.abandon_transport(&movement, "transport traversal stopped because authoritative boarding, ride, exit, or waypoint checks failed".into()).await;
            }
        }
        self.pending_movement = Some(movement);
        true
    }
}

fn nearest_visible_transport(
    entities: &BTreeMap<EntityId, wow_state::entities::EntityState>,
    entry: u32,
    map: u32,
    from: Vec3,
) -> Option<EntityId> {
    entities
        .values()
        .filter(|entity| entity.entry == entry && entity.transport_source.is_some())
        .filter_map(|entity| {
            entity
                .position
                .filter(|position| position.map == map && position.point.is_finite())
                .map(|position| (entity.id, position.point))
        })
        .min_by(|(_, left), (_, right)| left.distance(from).total_cmp(&right.distance(from)))
        .map(|(id, _)| id)
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_engine;
    use super::*;
    use crate::movement::transport::{TransportProgress, TransportTraversal};
    use wow_state::transport::TransportState;

    fn position(map: u32, x: f32) -> WorldPosition {
        WorldPosition {
            map,
            point: Vec3::new(x, 0.0, 0.0),
            orientation: 0.0,
        }
    }

    fn passenger_engine() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let start = position(1, 0.0);
        let exit = position(2, 10.0);
        let destination = position(2, 200.0);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(start);
        state.transport = TransportState {
            attached: Some(true),
            transport: Some(EntityId(7)),
            relative_position: Some(Vec3::default()),
            relative_orientation: Some(0.0),
            transport_time: Some(9),
        };
        let (mut engine, proxy) = test_engine(Mission::quest(MissionId(1)), state);
        engine.transport_routes = Some(Default::default());
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            2.0,
            Some(GameplayCommand::Interact(EntityId(99))),
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        engine.pending_movement.as_mut().unwrap().transport = Some(ActiveTransportLeg {
            entry: 100,
            traversal: TransportTraversal {
                transport: EntityId(7),
                boarding_point: start,
                exit_point: exit,
                proximity: 3.5,
                max_vertical_delta: 3.0,
                max_observations: u16::MAX,
            },
            progress: TransportProgress {
                phase: TransportPhase::Riding,
                observations: 12,
            },
            started_at: Instant::now(),
            observation_revision: Some(StateRevision(1)),
        });
        (engine, proxy)
    }

    fn ownership(
        engine: &LaneEngine,
        epoch: MovementEpoch,
        allowed: bool,
        held: bool,
    ) -> LaneMessage {
        LaneMessage::Ownership {
            generation: engine.state.ownership,
            movement: epoch,
            bot_allowed: allowed,
            world_transfer_held: held,
        }
    }

    #[tokio::test]
    async fn position_aware_transport_selection_requires_validated_leg() {
        let start = position(1, 0.0);
        let destination = position(2, 200.0);
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(start);
        state.transport.attached = Some(false);
        let (mut engine, mut proxy) = test_engine(Mission::quest(MissionId(1)), state);
        engine.transport_routes = Some(Default::default());
        let work = engine.set_work(QuestWorkKey::TravelToObjective {
            quest: 1,
            objective: 0,
            destination,
        });
        engine.queue_world_movement(
            destination,
            2.0,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::SearchArea,
        );
        let movement = engine.pending_movement.take().unwrap();
        assert!(engine.tick_transport_leg(movement, start, None, None).await);
        assert!(engine.pending_movement.is_none());
        assert!(
            proxy.try_recv().is_err(),
            "no speculative movement without a validated leg"
        );
        assert!(
            engine
                .last_wait_reason
                .as_deref()
                .is_some_and(|r| r.contains("no validated leg route"))
        );
    }

    #[tokio::test]
    async fn transport_world_fence_keeps_only_semantic_leg_and_waits_for_new_passenger_state() {
        let (mut engine, mut proxy) = passenger_engine();
        let initial = engine.pending_movement.as_ref().unwrap();
        let old_id = initial.runtime.id;
        let old_leg_started = initial.transport.unwrap().started_at;
        let epoch = MovementEpoch(engine.state.movement_epoch.get() + 1);
        assert!(engine.handle(ownership(&engine, epoch, false, true)).await);
        assert!(engine.pending_movement.is_none());
        assert!(engine.suspended_transport.is_some());
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::WorldChanged {
                        character_guid: 1,
                        position: position(2, 10.0),
                    }
                ))
                .await
        );
        let resumed = engine.pending_movement.as_ref().unwrap();
        assert_ne!(resumed.runtime.id, old_id);
        assert_eq!(resumed.runtime.epoch, epoch);
        assert_eq!(resumed.destination, position(2, 200.0));
        assert_eq!(resumed.transport.unwrap().started_at, old_leg_started);
        assert!(
            resumed.resume.is_none(),
            "old entity interaction must be replanned"
        );
        assert!(engine.suspended_transport.is_none());
        assert!(engine.tick_movement().await);
        assert!(proxy.try_recv().is_err());
        assert!(engine.handle(ownership(&engine, epoch, true, false)).await);
        assert!(engine.tick_movement().await);
        assert_eq!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .transport
                .unwrap()
                .progress
                .phase,
            TransportPhase::Riding
        );
        assert!(
            proxy.try_recv().is_err(),
            "no movement while new-world attachment is unknown"
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::Transport {
                    state: TransportState {
                        attached: Some(false),
                        ..Default::default()
                    },
                }))
                .await
        );
        assert!(engine.tick_movement().await);
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .transport
                .is_none()
        );
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().destination,
            position(2, 200.0)
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn transport_intent_does_not_survive_unrelated_fences_or_wrong_arrivals() {
        for (held, arriving_map) in [(false, 2), (true, 3)] {
            let (mut engine, mut proxy) = passenger_engine();
            let epoch = MovementEpoch(engine.state.movement_epoch.get() + 1);
            assert!(engine.handle(ownership(&engine, epoch, false, held)).await);
            assert!(
                engine
                    .handle(LaneMessage::Observation(
                        ProtocolObservation::WorldChanged {
                            character_guid: 1,
                            position: position(arriving_map, 10.0),
                        }
                    ))
                    .await
            );
            assert!(engine.pending_movement.is_none());
            assert!(engine.suspended_transport.is_none());
            assert!(proxy.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn transport_ride_retains_empty_quest_hub_work_and_waits_for_new_identity_metadata() {
        use wow_state::transport::{TransportKind, TransportSource};
        let (mut engine, mut proxy) = passenger_engine();
        engine.pending_movement.as_mut().unwrap().purpose = MovementPurpose::EmptyQuestHub;
        // Ground-only empty quest journal prerequisites are not ride prerequisites.
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_some());
        let epoch = MovementEpoch(engine.state.movement_epoch.get() + 1);
        assert!(engine.handle(ownership(&engine, epoch, false, true)).await);
        assert!(
            engine
                .handle(LaneMessage::Observation(
                    ProtocolObservation::WorldChanged {
                        character_guid: 1,
                        position: position(2, 10.0)
                    }
                ))
                .await
        );
        assert!(engine.handle(ownership(&engine, epoch, true, false)).await);
        let new_id = EntityId(8);
        engine.state.authoritative.entities.0.insert(
            new_id,
            wow_state::entities::EntityState {
                id: new_id,
                entry: 100,
                ..Default::default()
            },
        );
        assert!(
            engine
                .handle(LaneMessage::Observation(ProtocolObservation::Transport {
                    state: TransportState {
                        attached: Some(true),
                        transport: Some(new_id),
                        relative_position: Some(Vec3::default()),
                        relative_orientation: Some(0.0),
                        transport_time: Some(10),
                    }
                }))
                .await
        );
        assert!(engine.tick_movement().await);
        assert_eq!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .transport
                .unwrap()
                .traversal
                .transport,
            EntityId(7)
        );
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&new_id)
            .unwrap()
            .transport_source = Some(TransportSource {
            kind: TransportKind::Mobile,
            game_object_state: None,
            path_progress_ms: None,
        });
        assert!(engine.tick_movement().await);
        assert_eq!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .transport
                .unwrap()
                .traversal
                .transport,
            new_id
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn elapsed_time_does_not_release_attached_passenger_without_ground_proof() {
        let (mut engine, mut proxy) = passenger_engine();
        engine
            .pending_movement
            .as_mut()
            .unwrap()
            .transport
            .as_mut()
            .unwrap()
            .started_at = Instant::now() - Duration::from_secs(3600);
        assert!(engine.tick_movement().await);
        assert!(
            engine
                .pending_movement
                .as_ref()
                .unwrap()
                .transport
                .is_some()
        );
        assert!(proxy.try_recv().is_err());
        // Explicit detach (at the wrong position) ends this failed leg; it
        // cannot authorize ground motion from an unproved exit.
        engine.state.authoritative.transport = TransportState {
            attached: Some(false),
            ..Default::default()
        };
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
    }
}
