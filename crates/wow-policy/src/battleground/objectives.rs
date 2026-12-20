use wow_domain::{EntityId, Vec3, WorldPosition};
#[derive(Clone, Debug)]
pub struct Objective {
    pub id: u32,
    pub observed_entity: Option<EntityId>,
    pub friendly: bool,
    pub trusted_position: Option<Vec3>,
}
pub fn can_interact(in_battleground: bool, objective: &Objective) -> bool {
    in_battleground && !objective.friendly && objective.observed_entity.is_some()
}
pub fn deterministic_position(objective: &Objective) -> Option<Vec3> {
    objective.trusted_position
}

/// A grounded, non-interacting Warsong objective. Stock AzerothCore applies
/// the opposing flag aura only after a player picks up that flag. Do not use
/// the entity's default hostility as positive team evidence.
pub fn warsong_flag_escort(snapshot: &wow_state::Snapshot) -> Option<(EntityId, WorldPosition)> {
    use wow_state::{battleground::BattlegroundQueueStatus, entities::EntityKind};
    const WARSONG_GULCH: u32 = 489;
    const TIMER_ACTIVE: u32 = 4247;
    const HORDE_FLAG_CARRIER_AURA: u32 = 23333;
    const ALLIANCE_FLAG_CARRIER_AURA: u32 = 23335;
    let state = &snapshot.state;
    let from = state.position.player?;
    let player = EntityId(state.session.character_guid?);
    let bg = &state.battleground;
    if !state.session.in_world
        || from.map != WARSONG_GULCH
        || bg.map_id != Some(WARSONG_GULCH)
        || bg.world_states.get(&TIMER_ACTIVE) != Some(&1)
        || bg.queues.len() != 1
        || state.auras.has_any(
            player,
            &[HORDE_FLAG_CARRIER_AURA, ALLIANCE_FLAG_CARRIER_AURA],
        )
    {
        return None;
    }
    let queue = bg.queues.values().next()?;
    if queue.status != BattlegroundQueueStatus::InProgress
        || queue.map_id != Some(WARSONG_GULCH)
        || queue.auto_leave_time_ms != Some(0)
    {
        return None;
    }
    let friendly_carry = if queue.team_alliance? {
        HORDE_FLAG_CARRIER_AURA
    } else {
        ALLIANCE_FLAG_CARRIER_AURA
    };
    let mut carriers = state.entities.0.values().filter_map(|entity| {
        if entity.id == player
            || entity.kind != EntityKind::Player
            || entity.hostile
            || !entity.health.is_some_and(|(health, _)| health > 0)
            || !state.auras.has_any(entity.id, &[friendly_carry])
        {
            return None;
        }
        let position = entity.position?;
        (position.map == from.map && position.point.is_finite()).then_some((entity.id, position))
    });
    let (carrier, position) = carriers.next()?;
    // Contradictory carrier evidence must not steer movement.
    if carriers.next().is_some() {
        return None;
    }
    let distance = from.point.distance(position.point);
    ((distance > 10. && distance <= 45.) && (from.point.z - position.point.z).abs() <= 4.)
        .then_some((carrier, position))
}
