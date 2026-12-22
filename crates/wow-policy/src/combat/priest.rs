//! Conservative Discipline pre-shielding for a deliberately observed group tank.
use wow_domain::{EntityId, StateRevision};
use wow_state::{Snapshot, entities::EntityKind};

// Stock client 12340 excludes aura 6788 for all Power Word: Shield ranks.
// The historical Discipline policy used the 70% injured-target threshold.
const SHIELD_FAMILY: u32 = 17;
use wow_state::auras::WEAKENED_SOUL;

pub fn select_tank_shield(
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
    let mut candidates: Vec<_> = state
        .group
        .members
        .iter()
        .filter_map(|member| {
            let target = member.entity;
            if target == player
                || !member.online
                || !member
                    .role
                    .as_deref()
                    .is_some_and(|role| role.eq_ignore_ascii_case("tank"))
            {
                return None;
            }
            let entity = state.entities.0.get(&target)?;
            if entity.kind != EntityKind::Player
                || entity.hostile
                || entity.in_combat() != Some(true)
            {
                return None;
            }
            let (cur, max) = entity.health?;
            if cur == 0 || max == 0 || u64::from(cur) * 100 > u64::from(max) * 70 {
                return None;
            }
            let at = entity.position?;
            if at.map != position.map || !at.point.is_finite() || !position.point.is_finite() {
                return None;
            }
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
            Some((target, revision, position.point.distance(at.point)))
        })
        .collect();
    candidates.sort_unstable_by(|a, b| a.2.total_cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
    candidates
        .into_iter()
        .find_map(|(target, revision, distance)| {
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
