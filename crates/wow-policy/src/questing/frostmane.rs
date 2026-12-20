//! Scope the Frostmane Hold trigger to the verified server journal and player.
use wow_domain::{EntityId, FROSTMANE_HOLD_QUEST_ID, FROSTMANE_HOLD_TRIGGER, WorldPosition};
use wow_state::{Snapshot, quests::QuestTargetKind};

pub fn kills_confirmed(snapshot: &Snapshot) -> bool {
    const FROSTMANE_HEADHUNTER: u32 = 1123;
    const REQUIRED_KILLS: u32 = 5;
    let quests = &snapshot.state.quests;
    let Some(progress) = quests.active.get(&FROSTMANE_HOLD_QUEST_ID) else {
        return false;
    };
    let Some(definition) = quests.definitions.get(&FROSTMANE_HOLD_QUEST_ID) else {
        return false;
    };
    !progress.complete
        && definition.quest == FROSTMANE_HOLD_QUEST_ID
        && definition.targets.iter().any(|objective| {
            objective.kind == QuestTargetKind::Creature
                && objective.entry == FROSTMANE_HEADHUNTER
                && objective.required == REQUIRED_KILLS
                && progress
                    .objectives
                    .get(objective.slot)
                    .is_some_and(|&count| count >= REQUIRED_KILLS)
        })
}

pub fn eligible_position(snapshot: &Snapshot, player: EntityId) -> Option<WorldPosition> {
    use wow_navigation::LocomotionMode;
    let state = &snapshot.state;
    let position = state.position.player?;
    let entity = state.entities.0.get(&player)?;
    let locomotion = LocomotionMode::from_server_flags(true, state.position.flags);
    (state.session.in_world
        && state.session.character_guid == Some(player.0)
        && position.map == FROSTMANE_HOLD_TRIGGER.map
        && position.point.is_finite()
        && entity.health.is_some_and(|(health, _)| health > 0)
        && entity.in_combat() == Some(false)
        && entity.mounted() == Some(false)
        && !state
            .auras
            .has_any(player, &[wow_state::life::GHOST_AURA_SPELL_ID])
        && state.control.mover.is_none()
        && state.transport.attached != Some(true)
        && locomotion == LocomotionMode::Ground
        && !locomotion.blocks_ground_steps(state.position.flags)
        && state
            .active_cast_at(player, wow_domain::time::Millis::wall_clock_now().0)
            .is_none()
        && crate::combat::engagement::attackers(snapshot).is_empty()
        && kills_confirmed(snapshot))
    .then_some(position)
}

pub fn can_activate(snapshot: &Snapshot, player: EntityId) -> bool {
    !snapshot.state.position.moving
        && eligible_position(snapshot, player)
            .is_some_and(wow_domain::is_inside_frostmane_hold_trigger)
}
