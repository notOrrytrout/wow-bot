use wow_domain::{EntityId, percentage::whole_percent};
use wow_state::{Snapshot, entities::EntityKind};

const CLUSTER_RADIUS_YARDS: f32 = 9.;

/// Apply survival limits to an optional pull, not to a defensive response.
/// Intent, target authorization, range, and spell validation stay with callers.
pub fn voluntary_pull_is_safe(snapshot: &Snapshot, target: EntityId) -> bool {
    voluntary_pull_is_safe_with_level_rule(snapshot, target, |player, target| {
        target <= player.saturating_add(2)
    })
}

pub(crate) fn voluntary_pull_is_safe_with_level_rule(
    snapshot: &Snapshot,
    target: EntityId,
    level_eligible: impl FnOnce(u32, u32) -> bool,
) -> bool {
    let state = &snapshot.state;
    let Some(target) = state.entities.0.get(&target) else {
        return false;
    };
    if target.kind != EntityKind::Unit
        || target.is_dead()
        || super::engagement::is_attacking_player_or_group(snapshot, target.id)
    {
        return false;
    }
    let Some(player_position) = state.control.active_position(state.position.player) else {
        return false;
    };
    let Some(target_position) = target.position else {
        return false;
    };
    if target_position.map != player_position.map
        || !target_position.point.is_finite()
        || !player_position.point.is_finite()
    {
        return false;
    }
    let player = state
        .session
        .character_guid
        .and_then(|id| state.entities.0.get(&EntityId(id)));
    let percentage = |value: (u32, u32)| whole_percent(value.0, value.1);
    let health = player.and_then(|player| player.health).and_then(percentage);
    let mana = player
        .filter(|player| player.power_type == Some(0))
        .and_then(|player| player.power)
        .and_then(percentage);
    let level_ineligible = matches!(
        (player.and_then(|player| player.level), target.level),
        (Some(player), Some(target)) if !level_eligible(player, target)
    );
    if level_ineligible
        || health.is_some_and(|health| health < 45)
        || mana.is_some_and(|mana| mana < 20)
    {
        return false;
    }
    let clustered = state
        .entities
        .0
        .values()
        .filter(|other| {
            other.id != target.id
                && other.kind == EntityKind::Unit
                && other.hostile
                && !other.is_dead()
                && other.position.is_some_and(|position| {
                    position.map == target_position.map
                        && position.point.is_finite()
                        && position.point.distance(target_position.point) <= CLUSTER_RADIUS_YARDS
                })
        })
        .take(3)
        .count();
    clustered == 0
        || (clustered < 3
            && health.is_none_or(|health| health >= 75)
            && mana.is_none_or(|mana| mana >= 45))
}
