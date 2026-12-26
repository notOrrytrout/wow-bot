use super::*;
use wow_policy::questing::frostmane;

impl LaneEngine {
    pub(super) fn defer_frostmane_exploration(&mut self) {
        self.search_retry_after.insert(
            (FROSTMANE_HOLD_QUEST_ID, usize::MAX, 0),
            Instant::now() + QUEST_SEARCH_RETRY_DELAY,
        );
    }

    pub(super) async fn tick_frostmane_exploration(&mut self, snapshot: &Snapshot) -> bool {
        if !matches!(
            self.state.mission.intent,
            MissionIntent::Quest | MissionIntent::Goal { .. }
        ) || !self
            .state
            .mission
            .permissions
            .contains(PermissionSet::QUEST)
        {
            return true;
        }
        let Some(player) = self.authoritative_player_id() else {
            return true;
        };
        if let Some(attempt) = self.frostmane_exploration_attempt {
            if attempt.payload == player {
                self.defer_frostmane_exploration();
                self.waiting(if Instant::now() < attempt.deadline {
                    "Frostmane Hold exploration submitted; awaiting authoritative quest completion".into()
                } else {
                    "Frostmane Hold exploration confirmation expired; deferring uncertain credit without replay".into()
                });
                return true;
            }
            // A different authoritative character does not inherit this attempt.
            self.frostmane_exploration_attempt = None;
        }
        let Some(from) = frostmane::eligible_position(snapshot, player) else {
            self.defer_frostmane_exploration();
            self.waiting("Frostmane Hold exploration is waiting for the verified living player to be safe on map 0".into());
            return true;
        };
        if is_inside_frostmane_hold_trigger(from) {
            if snapshot.state.position.moving {
                self.waiting(
                    "Frostmane Hold exploration is waiting for authoritative stationary position"
                        .into(),
                );
                return true;
            }
            self.last_dispatch = DispatchOutcome::Rejected;
            let running = self
                .propose_command(GameplayCommand::ExploreFrostmaneHold { player }, true)
                .await;
            self.defer_frostmane_exploration();
            return running;
        }
        if self.pending_movement.is_some()
            || !self.state.mission.permissions.contains(PermissionSet::MOVE)
        {
            return true;
        }
        let destination = self
            .movement_controller
            .as_ref()
            .and_then(|controller| {
                controller
                    .project_grounded_waypoint(FROSTMANE_HOLD_TRIGGER)
                    .ok()
            })
            .filter(|destination| destination.point.distance(FROSTMANE_HOLD_TRIGGER.point) <= 2.0);
        let Some(destination) = destination else {
            self.defer_frostmane_exploration();
            self.waiting(
                "Frostmane Hold exploration has no validated ground near the verified trigger"
                    .into(),
            );
            return true;
        };
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: FROSTMANE_HOLD_QUEST_ID,
            // This is location work, not a reported kill/progress slot.
            objective: usize::MAX,
            destination,
        });
        self.queue_world_movement(
            destination,
            3.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::FrostmaneExploration,
        );
        true
    }

    pub(super) fn frostmane_movement_is_current(&self) -> bool {
        self.state
            .mission
            .permissions
            .contains(PermissionSet::MOVE | PermissionSet::QUEST)
            && self.authoritative_player_id().is_some_and(|player| {
                frostmane::eligible_position(
                    &Snapshot::from_state(&self.state.authoritative),
                    player,
                )
                .is_some()
            })
    }
}
