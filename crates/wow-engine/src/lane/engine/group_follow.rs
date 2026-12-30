//! Group following owns one bounded shared movement operation. It never
//! sends its own movement packets or infers a destination from a stale roster.
use super::*;
use wow_policy::group::{
    encounter,
    follow::{follow_anchor, role_stop_distance},
    recovery::{GroupRecoveryHold, recovery_hold},
};
use wow_state::group::GroupLifecycle;

const FOLLOW_REPLAN_DISTANCE: f32 = 4.;

/// Bind an operation to the group and the exact selected anchor, role and
/// control generation. Roster refreshes that do not change membership/roles
/// keep the generation; any real change requires a newly selected operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct GroupFollowKey {
    group: EntityId,
    group_generation: u64,
    member: EntityId,
    player: EntityId,
    role: GroupRole,
    mission: MissionRevision,
    permission: PermissionRevision,
    ownership: OwnershipGeneration,
    worker: WorkerGeneration,
    epoch: MovementEpoch,
}

impl GroupFollowKey {
    fn owns(self, engine: &LaneEngine) -> bool {
        self.mission == engine.state.mission_revision
            && self.permission == engine.state.permission_revision
            && self.ownership == engine.state.ownership
            && self.worker == engine.state.worker
            && self.epoch == engine.state.movement_epoch
            && engine.state.runnable()
            && engine.state.activation == ActivationStage::Act
            && engine.state.authoritative.session.in_world
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct GroupFollowRetry {
    key: GroupFollowKey,
    anchor: Option<WorldPosition>,
    player: Option<WorldPosition>,
}
impl GroupFollowRetry {
    fn unchanged(self, plan: GroupFollowPlan, from: WorldPosition) -> bool {
        self.key == plan.key
            && self
                .anchor
                .is_some_and(|p| p.map == plan.position.map && p.point == plan.position.point)
            && self
                .player
                .is_some_and(|p| p.map == from.map && p.point == from.point)
    }
}

#[derive(Clone, Copy, Debug)]
struct GroupFollowPlan {
    key: GroupFollowKey,
    position: WorldPosition,
    gap: f32,
}

impl LaneEngine {
    fn group_follow_plan(
        &self,
        snapshot: &Snapshot,
        player: EntityId,
    ) -> Result<GroupFollowPlan, &'static str> {
        let state = &snapshot.state;
        let role = self
            .effective_mission_group_role(snapshot)
            .ok_or("group follow is waiting for a compatible role")?;
        if !self.state.runnable()
            || self.state.activation != ActivationStage::Act
            || !self.state.mission.permissions.contains(PermissionSet::MOVE)
            || !state.session.in_world
            || state.session.character_guid != Some(player.0)
            || self.player_life_status() != PlayerLifeStatus::Alive
        {
            return Err("group follow ownership or player evidence changed");
        }
        if state.group.lifecycle != GroupLifecycle::Active {
            return Err("group follow is waiting for a confirmed roster");
        }
        if state.control.mover.is_some()
            || state.taxi.in_flight
            || state.taxi.awaiting_flight
            || state
                .active_cast_at(player, Millis::wall_clock_now().0)
                .is_some()
                && !self.travel_preparation_holds_movement()
            || wow_navigation::LocomotionMode::Ground.blocks_ground_steps(state.position.flags)
        {
            return Err("group follow is waiting for grounded player movement");
        }
        if state
            .entities
            .0
            .get(&player)
            .and_then(|entity| entity.in_combat())
            != Some(false)
            || encounter::from_observed(snapshot)
                .preferred_target
                .is_some()
            || !wow_policy::combat::engagement::attackers(snapshot).is_empty()
        {
            return Err("group follow is waiting for observed combat to settle");
        }
        if let Some(hold) = recovery_hold(snapshot, role) {
            return Err(match hold {
                GroupRecoveryHold::LowPlayerHealth => "group recovery: low player health",
                GroupRecoveryHold::LowHealerMana(_) => "group recovery: low healer mana",
            });
        }
        let player_position = state
            .position
            .player
            .ok_or("group follow is waiting for authoritative player position")?;
        let (group, _) = state
            .group
            .roster_identity
            .ok_or("group follow is waiting for a confirmed roster")?;
        let anchor = follow_anchor(snapshot, player, role)
            .ok_or("group follow is waiting for a current eligible roster anchor")?;
        if anchor.member == player
            || group.0 == 0
            || anchor.position.map != player_position.map
            || !anchor.position.point.is_finite()
            || !anchor.position.orientation.is_finite()
            || !player_position.point.is_finite()
        {
            return Err("group follow is waiting for a current eligible roster anchor");
        }
        let stamp = self.state.stamp();
        Ok(GroupFollowPlan {
            key: GroupFollowKey {
                group,
                group_generation: state.group.generation,
                member: anchor.member,
                player,
                role,
                mission: stamp.mission,
                permission: stamp.permission,
                ownership: stamp.ownership,
                worker: stamp.worker,
                epoch: stamp.movement,
            },
            position: anchor.position,
            gap: role_stop_distance(role),
        })
    }

    /// Queue an exact observed anchor, not a projected point or direct client
    /// step. The ordinary route planner and movement validator own all work.
    pub(super) async fn tick_group_follow(
        &mut self,
        snapshot: &Snapshot,
        player: Option<EntityId>,
    ) -> bool {
        if self.pending_movement.is_some() {
            return true;
        }
        let plan = match player
            .ok_or("group follow is waiting for player identity")
            .and_then(|player| self.group_follow_plan(snapshot, player))
        {
            Ok(plan) => plan,
            Err(reason) => {
                self.waiting(reason.into());
                return true;
            }
        };
        if self
            .movement_controller
            .as_ref()
            .is_none_or(|controller| !controller.has_navigation_data())
        {
            self.waiting("group follow requires navigation data".into());
            return true;
        }
        let Some(from) = snapshot.state.position.player else {
            return true;
        };
        if from.point.distance(plan.position.point) <= plan.gap {
            self.waiting("group follow is within role spacing".into());
            return true;
        }
        if self
            .group_follow_retry
            .is_some_and(|retry| retry.unchanged(plan, from))
        {
            self.waiting(
                "group follow deferred until the failed anchor or player position changes".into(),
            );
            return true;
        }
        self.group_follow_retry = None;
        if let Some(controller) = &self.movement_controller {
            controller.clear_route();
        }
        // The common movement owner is also used by escort and strategy
        // travel, with no quest action to resume from an arrival.
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination: plan.position,
        });
        self.queue_world_movement(
            plan.position,
            plan.gap,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::GroupFollow(plan.key),
        );
        true
    }

    /// Revalidate the actual current roster anchor before installing a
    /// completed plan or dispatching another step. Existing passenger riding
    /// is handled by the common transport lifecycle until safely detached.
    /// Never stop a mover owned by a different control generation.
    pub(super) async fn reconcile_group_follow_movement(&mut self) -> bool {
        let Some(active) = self.pending_movement.as_ref() else {
            return false;
        };
        let MovementPurpose::GroupFollow(key) = active.purpose else {
            return false;
        };
        let owned = key.owns(self) && active.runtime.epoch == self.state.movement_epoch;
        if owned && active.transport.is_some() && self.transport_passenger_hold(Some(active)) {
            return false;
        }
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        let current = if owned {
            self.authoritative_player_id()
                .ok_or("group follow is waiting for player identity")
                .and_then(|player| self.group_follow_plan(&snapshot, player))
        } else {
            Err("group follow ownership or player evidence changed")
        };
        let reason = match current {
            Ok(plan)
                if plan.key == key
                    && plan.position.map == active.destination.map
                    && plan.position.point.distance(active.destination.point)
                        < FOLLOW_REPLAN_DISTANCE =>
            {
                // A moving anchor may have come towards the player since the
                // original route was installed. Do not walk beyond this gap.
                if snapshot.state.position.player.is_some_and(|player| {
                    player.point.distance(plan.position.point) <= plan.gap
                        && player.point.distance(active.destination.point) > active.acceptable_range
                }) {
                    Some("group follow is within role spacing")
                } else {
                    None
                }
            }
            Ok(_) => Some("group follow anchor or scope changed; replanning"),
            Err(reason) => Some(reason),
        };
        let Some(reason) = reason else {
            return false;
        };
        let movement = self
            .pending_movement
            .take()
            .expect("group follow is active");
        self.cancel_route_job();
        self.local_vision.clear();
        if let Some(controller) = &self.movement_controller {
            controller.clear_route();
        }
        self.clear_quest_search_focus(movement.work.id);
        // A changed anchor or scope is itself new eligibility evidence.
        self.group_follow_retry = None;
        if owned
            && (movement.awaiting_progress
                || movement.lifecycle.dispatched.is_some()
                || self.state.authoritative.position.moving)
        {
            self.stop_owned_movement(&movement, reason).await;
        }
        self.waiting(reason.into());
        true
    }

    pub(super) fn record_failed_group_follow(&mut self, key: GroupFollowKey) {
        self.group_follow_retry = Some(GroupFollowRetry {
            key,
            anchor: self
                .state
                .authoritative
                .entities
                .0
                .get(&key.member)
                .and_then(|e| e.position),
            player: self.state.authoritative.position.player,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::test_engine;
    use super::*;
    use wow_state::{
        entities::{EntityKind, EntityState},
        group::{GroupLootMethod, GroupMember, ObservedGroupRoster},
    };

    const PLAYER: EntityId = EntityId(1);
    const ANCHOR: EntityId = EntityId(2);
    const GROUP: EntityId = EntityId(10);

    fn pos(x: f32) -> WorldPosition {
        WorldPosition {
            map: 1,
            point: Vec3::new(x, 0., 0.),
            orientation: 0.,
        }
    }

    fn fixture() -> (LaneEngine, mpsc::Receiver<WorkerToProxy>) {
        let mut state = wow_state::AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(PLAYER.0);
        state.position.player = Some(pos(0.));
        state.capabilities.class_id = Some(4);
        for (id, position) in [(PLAYER, pos(0.)), (ANCHOR, pos(30.))] {
            state.entities.0.insert(
                id,
                EntityState {
                    id,
                    kind: EntityKind::Player,
                    position: Some(position),
                    unit_flags: Some(0),
                    health: Some((100, 100)),
                    ..EntityState::default()
                },
            );
        }
        state.group.update_roster(ObservedGroupRoster {
            group: GROUP,
            counter: 1,
            leader: ANCHOR,
            raid: false,
            self_role: None,
            members: vec![GroupMember {
                entity: ANCHOR,
                online: true,
                role: Some("tank".into()),
                ..GroupMember::default()
            }],
            loot_method: GroupLootMethod::NeedBeforeGreed,
        });
        let mut mission = Mission::quest(MissionId(1));
        mission.intent = MissionIntent::Party {
            role: GroupRole::Auto,
        };
        let (mut engine, proxy) = test_engine(mission, state);
        // Empty extracted-navigation stand-in: the queue is allowed, not an
        // invented ground path. These tests do not require external files.
        let directory = std::env::temp_dir();
        engine.movement_controller = Some(
            wow_navigation::MovementController::new_with_mmaps(
                wow_navigation::TerrainSampler::new(&directory).unwrap(),
                &directory,
            )
            .unwrap(),
        );
        (engine, proxy)
    }

    async fn start(engine: &mut LaneEngine) {
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_group_follow(&snapshot, Some(PLAYER)).await);
        assert!(matches!(
            engine.pending_movement.as_ref().map(|m| m.purpose),
            Some(MovementPurpose::GroupFollow(_))
        ));
    }

    #[tokio::test]
    async fn group_follow_queues_shared_ownership_and_vision_not_direct_steps() {
        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        let pending = engine.pending_movement.as_ref().unwrap();
        let MovementPurpose::GroupFollow(key) = pending.purpose else {
            panic!("expected group follow");
        };
        assert_eq!(key.member, ANCHOR);
        assert_eq!(key.group, GROUP);
        assert_eq!(key.role, GroupRole::Melee);
        assert_eq!(pending.destination, pos(30.));
        assert_eq!(pending.acceptable_range, 5.);
        assert!(pending.resume.is_none() && pending.resume_pending.is_none());
        assert!(
            proxy.try_recv().is_err(),
            "selection does not emit a movement packet"
        );
        engine.observe_vision_player_pose(
            pos(0.),
            engine.state.authoritative.position.client_time,
            true,
        );
        assert!(
            engine
                .navigation_vision_context(
                    engine.pending_movement.as_ref().unwrap(),
                    pos(0.),
                    wow_navigation::LocomotionMode::Ground,
                )
                .is_some(),
            "group follow uses the same advisory sensor context"
        );
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_some());
        assert!(
            engine.route_job.is_some(),
            "normal owned-route planner handles the follow"
        );
        engine.cancel_route_job();
        assert!(
            proxy.try_recv().is_err(),
            "no direct MoveTo without an accepted route"
        );
    }

    #[tokio::test]
    async fn unresolved_auto_follows_with_neutral_gap_but_conflicting_explicit_role_holds() {
        let (mut engine, mut proxy) = fixture();
        engine.state.authoritative.capabilities.class_id = None;
        start(&mut engine).await;
        let movement = engine.pending_movement.as_ref().unwrap();
        let MovementPurpose::GroupFollow(key) = movement.purpose else {
            panic!("expected group follow");
        };
        assert_eq!(key.role, GroupRole::Auto);
        assert_eq!(
            movement.acceptable_range,
            role_stop_distance(GroupRole::Auto)
        );
        assert!(proxy.try_recv().is_err());

        let (mut engine, mut proxy) = fixture();
        engine.state.mission.intent = MissionIntent::Party {
            role: GroupRole::Healer,
        };
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_group_follow(&snapshot, Some(PLAYER)).await);
        assert!(
            engine.pending_movement.is_none(),
            "known rogue cannot fulfill healer role"
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn moved_anchor_retires_old_route_and_replans_immediately() {
        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        let old = engine.pending_movement.as_ref().unwrap().runtime.id;
        assert!(engine.tick_movement().await);
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&ANCHOR)
            .unwrap()
            .position = Some(pos(35.));
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(
            engine
                .route_job
                .as_ref()
                .is_none_or(|job| job.cancellation.is_cancelled())
        );
        assert!(proxy.try_recv().is_err());
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_group_follow(&snapshot, Some(PLAYER)).await);
        assert!(
            engine.pending_movement.is_some(),
            "changed anchor reopens planning immediately"
        );
        let next = engine.pending_movement.as_ref().unwrap();
        assert_ne!(next.runtime.id, old);
        assert_eq!(next.destination, pos(35.));
    }

    #[tokio::test]
    async fn failed_follow_defers_unchanged_anchor_and_reopens_on_observed_movement() {
        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        let movement = engine.pending_movement.take().unwrap();
        let MovementPurpose::GroupFollow(key) = movement.purpose else {
            panic!("group follow expected")
        };
        engine.record_failed_group_follow(key);
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_group_follow(&snapshot, Some(PLAYER)).await);
        assert!(engine.pending_movement.is_none());
        assert!(proxy.try_recv().is_err());
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&ANCHOR)
            .unwrap()
            .position = Some(pos(35.));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_group_follow(&snapshot, Some(PLAYER)).await);
        assert_eq!(
            engine.pending_movement.as_ref().unwrap().destination,
            pos(35.)
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn follow_cancels_on_roster_loss_combat_or_recovery_hold_without_new_pull() {
        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        engine.state.authoritative.group.clear_observed_roster();
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(proxy.try_recv().is_err());

        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&PLAYER)
            .unwrap()
            .health = Some((60, 100));
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert_eq!(
            engine.last_wait_reason.as_deref(),
            Some("group recovery: low player health")
        );
        assert!(proxy.try_recv().is_err());

        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        let enemy = EntityId(3);
        engine.state.authoritative.entities.0.insert(
            enemy,
            EntityState {
                id: enemy,
                kind: EntityKind::Unit,
                hostile: true,
                position: Some(pos(25.)),
                target: Some(ANCHOR),
                health: Some((100, 100)),
                unit_flags: Some(0x0008_0000),
                ..EntityState::default()
            },
        );
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert_eq!(
            encounter::from_observed(&snapshot).preferred_target,
            Some(enemy)
        );
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(
            proxy.try_recv().is_err(),
            "follow itself never dispatches an attack"
        );
    }

    #[tokio::test]
    async fn follow_wait_reasons_report_recovery_spacing_and_missing_anchor() {
        let (mut engine, mut proxy) = fixture();
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&ANCHOR)
            .unwrap()
            .position = Some(pos(4.));
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_group_follow(&snapshot, Some(PLAYER)).await);
        assert_eq!(
            engine.last_wait_reason.as_deref(),
            Some("group follow is within role spacing")
        );
        assert!(engine.pending_movement.is_none());

        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&ANCHOR)
            .unwrap()
            .position = None;
        let snapshot = Snapshot::from_state(&engine.state.authoritative);
        assert!(engine.tick_group_follow(&snapshot, Some(PLAYER)).await);
        assert_eq!(
            engine.last_wait_reason.as_deref(),
            Some("group follow is waiting for a current eligible roster anchor")
        );
        assert!(proxy.try_recv().is_err());

        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        engine.state.authoritative.group.members[0].role = Some("healer".into());
        let anchor = engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&ANCHOR)
            .unwrap();
        anchor.power_type = Some(0);
        anchor.power = Some((10, 100));
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert_eq!(
            engine.last_wait_reason.as_deref(),
            Some("group recovery: low healer mana")
        );
        assert!(proxy.try_recv().is_err());
    }

    #[tokio::test]
    async fn ownership_and_cross_map_anchor_changes_cannot_dispatch_old_follow() {
        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        engine.pending_movement.as_mut().unwrap().awaiting_progress = true;
        engine.state.authoritative.position.moving = true;
        // Model a new owner before the old planner would otherwise step.
        engine.state.ownership = engine.state.ownership.next();
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(
            proxy.try_recv().is_err(),
            "never stop or move a new owner's player"
        );

        let (mut engine, mut proxy) = fixture();
        start(&mut engine).await;
        engine
            .state
            .authoritative
            .entities
            .0
            .get_mut(&ANCHOR)
            .unwrap()
            .position = Some(WorldPosition { map: 2, ..pos(30.) });
        assert!(engine.tick_movement().await);
        assert!(engine.pending_movement.is_none());
        assert!(
            proxy.try_recv().is_err(),
            "do not guess an anchor on a different map"
        );
    }

    #[tokio::test]
    async fn group_follow_uses_common_ground_effect_route_gate() {
        use wow_state::ground_effects::GroundEffectObservation;
        let (mut engine, _proxy) = fixture();
        start(&mut engine).await;
        let caster = EntityId(3);
        engine.state.authoritative.entities.0.insert(
            caster,
            EntityState {
                id: caster,
                kind: EntityKind::Unit,
                hostile: true,
                ..EntityState::default()
            },
        );
        let area = EntityId(4);
        engine.state.authoritative.entities.0.insert(
            area,
            EntityState {
                id: area,
                ground_effect: Some(Box::new(GroundEffectObservation {
                    caster,
                    spell_id: 5740,
                    position: pos(15.),
                    radius_yards: 4.,
                    damage: None,
                    ticks: None,
                    server_cast_time_ms: Some(1),
                    observed_at_ms: Millis::wall_clock_now().0,
                    expires_at_ms: None,
                })),
                ..EntityState::default()
            },
        );
        let risk = engine.ground_route_risk(
            engine.pending_movement.as_ref().unwrap(),
            wow_navigation::LocomotionMode::Ground,
        );
        assert!(!risk.allows_route(pos(0.), &[pos(30.).point]));
        assert!(!risk.allows_step(pos(10.), pos(12.).point));
        assert!(risk.allows_step(pos(0.), pos(1.).point));
    }
}
