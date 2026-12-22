//! Restore an existing, observed Restoration heal-over-time effect without
//! replacing other players' effects or assuming missing auras are absent.
use wow_domain::{EntityId, distance::Yards};
use wow_state::{Snapshot, entities::EntityKind};

use super::selector::{HEALER_DIRECT_HEAL_THRESHOLD, aura_refresh_window_ms, highest_known_rank};
use crate::group::state::role_is_tank;

pub(super) const REJUVENATION_FAMILY: u32 = 774;
const MODERATE_INJURY_THRESHOLD: f64 = 0.85;

// A nearly gone sample has little value by the time the cast arrives. Together
// with the normal combat cycle, this also bounds reuse of the same sample.
const MIN_PRE_REFRESH_REMAINING_MS: u32 = 300;

pub(super) fn select_rejuvenation_refresh(
    snapshot: &Snapshot,
    attacker_id: EntityId,
    now_ms: u64,
) -> Option<(u32, EntityId)> {
    let state = &snapshot.state;
    if state.desync.suspect
        || state.capabilities.class_id != Some(11)
        || state.capabilities.specialization_tree != Some(2)
        || state.group.roster_identity.is_none()
        || !crate::safety::player_can_do_stationary_work(snapshot)
    {
        return None;
    }

    let player = state.session.character_guid.map(EntityId)?;
    let caster = state.entities.0.get(&player)?;
    if caster.in_combat() != Some(true)
        || caster.mounted() != Some(false)
        || !caster.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
    {
        return None;
    }

    // Use the current observed encounter's victim rather than scanning for
    // eligible tank roles and refreshing another group's unrelated combat.
    let attacker = state.entities.0.get(&attacker_id)?;
    let target = attacker.target?;
    attacker.position?;
    if target == player
        || !attacker.hostile
        || attacker.in_combat() != Some(true)
        || !attacker.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
        || !super::engagement::is_attacking_player_or_group(snapshot, attacker_id)
        || !state.group.members.iter().any(|member| {
            member.entity == target
                && member.online
                && member.role.as_deref().is_some_and(role_is_tank)
        })
    {
        return None;
    }

    let tank = state.entities.0.get(&target)?;
    let (health, max) = tank.health?;
    if tank.kind != EntityKind::Player || tank.hostile || tank.in_combat() != Some(true) || max == 0
    {
        return None;
    }
    let fraction = f64::from(health) / f64::from(max);
    if fraction <= HEALER_DIRECT_HEAL_THRESHOLD || fraction > MODERATE_INJURY_THRESHOLD {
        return None;
    }

    let spell = highest_known_rank(snapshot, REJUVENATION_FAMILY)?;
    let distance = Yards::between_world(state.position.player?, tank.position?)?.0;
    let (min, max) = super::spells::range_for(spell, false)?;
    if !(min..=max).contains(&distance) {
        return None;
    }

    state.auras.full_snapshot_revision.get(&target)?;
    let mut rejuvenations = state.auras.by_entity.get(&target)?.values().filter(|aura| {
        super::spells::metadata(aura.spell)
            .is_some_and(|metadata| metadata.family_id == REJUVENATION_FAMILY)
    });
    let owned = rejuvenations.next()?;
    if owned.caster != Some(player)
        || owned.positive != Some(true)
        || owned
            .observed_at_ms
            .is_none_or(|observed| observed > now_ms)
        || rejuvenations.next().is_some()
    {
        return None;
    }
    let remaining = owned.remaining_at(now_ms)?;
    if remaining <= MIN_PRE_REFRESH_REMAINING_MS
        || remaining > aura_refresh_window_ms(owned.max_duration_ms)
    {
        return None;
    }

    super::readiness::check_spell_readiness(snapshot, spell, Some(target), now_ms).ok()?;
    Some((spell, target))
}
