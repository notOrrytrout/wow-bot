//! Evidence-gated Discipline shields for observed healer groups.
use std::collections::BTreeSet;
use wow_domain::{EntityId, StateRevision, distance::Yards};
use wow_state::{
    Snapshot,
    auras::WEAKENED_SOUL,
    entities::{EntityKind, FactionReaction},
};

// Stock client 12340 excludes aura 6788 for all Power Word: Shield ranks.
// The historical Discipline policy used the 70% injured-tank threshold.
const SHIELD_FAMILY: u32 = 17;
const TANK_SHIELD_HEALTH_PERCENT: u32 = 70;
const CRITICAL_GROUP_HEALTH_PERCENT: u32 = 45;

fn health_at_or_below((current, maximum): (u32, u32), percent: u32) -> bool {
    current > 0 && u64::from(current) * 100 <= u64::from(maximum) * u64::from(percent)
}

/// Use the same threshold for direct-heal precedence and emergency shields.
pub fn is_critical_group_health(health: (u32, u32)) -> bool {
    health_at_or_below(health, CRITICAL_GROUP_HEALTH_PERCENT)
}

fn confirmed_direct_threats(snapshot: &Snapshot) -> BTreeSet<EntityId> {
    let entities = &snapshot.state.entities.0;
    super::engagement::attackers(snapshot)
        .into_iter()
        .filter_map(|id| {
            let attacker = entities.get(&id)?;
            let target = attacker.target?;
            let victim = entities.get(&target)?;
            // The general engagement detector allows target-only fallback.
            // Emergency shielding instead requires a living, explicitly
            // engaged hostile with a finite same-map location and exact victim.
            (attacker.in_combat() == Some(true)
                && (attacker.hostile || attacker.faction_reaction == FactionReaction::Hostile)
                && attacker
                    .health
                    .is_some_and(|(current, max)| current > 0 && current <= max)
                && Yards::between_world(attacker.position?, victim.position?).is_some())
            .then_some(target)
        })
        .collect()
}

/// Emergency shields precede ordinary tank prevention. The healer scheduler
/// calls this only when no legal self-heal or critical direct heal is ready.
pub fn select_group_shield(
    snapshot: &Snapshot,
    now_ms: u64,
    mut accepts: impl FnMut(u32, EntityId, StateRevision) -> bool,
) -> Option<(u32, EntityId, StateRevision)> {
    let state = &snapshot.state;
    if !state.session.in_world
        || state.desync.suspect
        || state.capabilities.class_id != Some(5)
        || state.capabilities.specialization_tree != Some(0)
        || state.group.roster_identity.is_none()
    {
        return None;
    }
    let player = EntityId(state.session.character_guid?);
    let position = state.position.player?;
    let ranks = super::spells::family_spells(SHIELD_FAMILY)?;
    let directly_threatened = confirmed_direct_threats(snapshot);
    let mut candidates: Vec<_> = state
        .group
        .members
        .iter()
        .filter_map(|member| {
            let target = member.entity;
            if target == player || !member.online {
                return None;
            }
            let role = member.role.as_deref()?;
            let tank = crate::group::state::role_is_tank(role);
            let assigned_ally = tank
                || ["damage", "dps", "healer", "melee", "ranged", "support"]
                    .iter()
                    .any(|name| role.eq_ignore_ascii_case(name));
            if !assigned_ally {
                return None;
            }
            let entity = state.entities.0.get(&target)?;
            if entity.kind != EntityKind::Player
                || entity.hostile
                || entity.in_combat() != Some(true)
            {
                return None;
            }
            let health = entity.health?;
            let emergency =
                directly_threatened.contains(&target) && is_critical_group_health(health);
            if !emergency && !(tank && health_at_or_below(health, TANK_SHIELD_HEALTH_PERCENT)) {
                return None;
            }
            // Prioritize the most injured emergency before the existing
            // nearest-tank ordering. The health threshold has checked max > 0.
            let priority = if emergency {
                f64::from(health.0) / f64::from(health.1)
            } else {
                1.0
            };
            let distance = Yards::between_world(position, entity.position?)?.0;
            let full = *state.auras.full_snapshot_revision.get(&target)?;
            let revision = state
                .auras
                .weakened_soul_removed_revision
                .get(&target)
                .copied()
                .map_or(full, |removed| full.max(removed));
            let auras = state.auras.by_entity.get(&target)?;
            if auras
                .values()
                .any(|aura| aura.spell == WEAKENED_SOUL || ranks.contains(&aura.spell))
            {
                return None;
            }
            Some((target, revision, distance, priority))
        })
        .collect();
    candidates.sort_unstable_by(|a, b| {
        a.3.total_cmp(&b.3)
            .then_with(|| a.2.total_cmp(&b.2))
            .then_with(|| a.0.cmp(&b.0))
    });
    candidates
        .into_iter()
        .find_map(|(target, revision, distance, _)| {
            ranks
                .iter()
                .copied()
                .find(|spell| {
                    super::spells::range_for(*spell, false)
                        .is_some_and(|(min, max)| min <= distance && distance <= max)
                        && super::readiness::check_spell_readiness(
                            snapshot,
                            *spell,
                            Some(target),
                            now_ms,
                        )
                        .is_ok()
                        && accepts(*spell, target, revision)
                })
                .map(|spell| (spell, target, revision))
        })
}
