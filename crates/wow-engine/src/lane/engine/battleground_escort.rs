use super::*;

const ESCORT_GAP: f32 = 10.;
const CARRIER_MOVEMENT_TO_REPLAN: f32 = 6.;

impl LaneEngine {
    fn grounded_escort_target(&self, snapshot: &Snapshot) -> Option<(EntityId, WorldPosition)> {
        let state = &snapshot.state;
        let player = self.authoritative_player_id()?;
        if !self.battleground_pvp_authorized()
            || !self.state.mission.permissions.contains(PermissionSet::MOVE)
            || self.player_life_status() != PlayerLifeStatus::Alive
            || !(self.player_is_on_foot() || self.gathering_travel_cleanup_required())
            || state.control.mover.is_some()
            || state.transport.attached == Some(true)
            || state
                .active_cast_at(player, wow_domain::time::Millis::wall_clock_now().0)
                .is_some()
                && !self.travel_preparation_holds_movement()
            || state
                .entities
                .0
                .get(&player)
                .and_then(|entity| entity.in_combat())
                != Some(false)
            || wow_navigation::LocomotionMode::Ground.blocks_ground_steps(state.position.flags)
            || !wow_policy::combat::engagement::attackers(snapshot).is_empty()
        {
            return None;
        }
        wow_policy::battleground::objectives::warsong_flag_escort(snapshot)
    }

    pub(super) fn select_battleground_combat_target(
        &self,
        snapshot: &Snapshot,
    ) -> Option<EntityId> {
        let protecting_escort = self.escorting_battleground_carrier()
            || self.grounded_escort_target(snapshot).is_some();
        wow_policy::battleground::combat::select_hostile_player_target_matching(
            snapshot,
            |target| {
                if !wow_policy::combat::survival::battleground_target_survivable(snapshot, target) {
                    return false;
                }
                if !protecting_escort {
                    return true;
                }
                let Ok(action) = wow_policy::combat::selector::select_action_with_next_swing_guard(
                    snapshot,
                    target,
                    self.warrior_next_swing.blocks_another_queue(),
                ) else {
                    return false;
                };
                crate::action::spatial::is_in_range(snapshot, &action.command) == Some(true)
                    && crate::action::spatial::line_of_sight_requirement(&action.command, |id| {
                        if self.los_blocked.contains(&id) {
                            crate::action::spatial::LineOfSightStatus::Blocked
                        } else {
                            crate::action::spatial::LineOfSightStatus::Unknown
                        }
                    })
                    .is_none()
            },
        )
    }

    pub(super) fn escorting_battleground_carrier(&self) -> bool {
        self.pending_movement
            .as_ref()
            .is_some_and(|m| matches!(m.purpose, MovementPurpose::BattlegroundEscort(_)))
    }

    pub(super) fn battleground_escort_is_current(&self, movement: &PendingMovement) -> bool {
        let MovementPurpose::BattlegroundEscort(carrier) = movement.purpose else {
            return true;
        };
        let Some((attempted, prior)) = self.last_battleground_escort else {
            return false;
        };
        let snapshot = Snapshot::from_state(&self.state.authoritative);
        attempted == carrier
            && self.select_battleground_combat_target(&snapshot).is_none()
            && self
                .grounded_escort_target(&snapshot)
                .is_some_and(|(current, position)| {
                    current == carrier
                        && position.map == prior.map
                        && position.point.distance(prior.point) < CARRIER_MOVEMENT_TO_REPLAN
                })
    }

    pub(super) fn queue_battleground_escort(&mut self, snapshot: &Snapshot) -> bool {
        if self.pending_movement.is_some()
            || self
                .movement_controller
                .as_ref()
                .is_none_or(|controller| !controller.has_navigation_data())
        {
            return false;
        }
        let Some((carrier, position)) = self.grounded_escort_target(snapshot) else {
            return false;
        };
        if self
            .last_battleground_escort
            .is_some_and(|(previous, prior)| {
                previous == carrier
                    && prior.map == position.map
                    && prior.point.distance(position.point) < CARRIER_MOVEMENT_TO_REPLAN
            })
        {
            return false;
        }
        let Some(point) = snapshot.state.position.player.and_then(|from| {
            wow_policy::group::follow::follow_destination(from, position, ESCORT_GAP)
        }) else {
            return false;
        };
        let destination = WorldPosition {
            point,
            orientation: 0.,
            ..position
        };
        let work = self.set_work(QuestWorkKey::TravelToObjective {
            quest: 0,
            objective: 0,
            destination,
        });
        self.last_battleground_escort = Some((carrier, position));
        self.queue_world_movement(
            destination,
            2.,
            None,
            PlanOrigin::SystemPolicy,
            work,
            MovementPurpose::BattlegroundEscort(carrier),
        );
        true
    }
}
