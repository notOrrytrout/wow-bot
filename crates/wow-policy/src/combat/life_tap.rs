use wow_domain::EntityId;
use wow_state::{
    Snapshot,
    entities::{EntityKind, FactionReaction},
};

use super::readiness::check_spell_readiness;

// Spell.dbc build 12340, Life Tap effect 0. For stock AzerothCore, the
// rank's maximum is BasePoints + 1 + trunc((MaxLevel - SpellLevel) * RealPointsPerLevel).
// The stock script debits this effect, not the zero nominal DBC power cost.
// Spell power and Improved Life Tap only affect the mana return. Stock
// Spell.dbc has no applicable ALL_EFFECTS/EFFECT1 spell modifier for this
// spell family mask. These bounds are not a custom-realm cost model.
const RANKS: [(u32, u32, u32); 8] = [
    (1454, 6, 40),
    (1455, 16, 86),
    (1456, 26, 158),
    (11687, 36, 248),
    (11688, 46, 346),
    (11689, 56, 867),
    (27222, 68, 1164),
    (57946, 80, 2040),
];

const MAX_MANA_PERCENT: u64 = 35;
const MIN_REMAINING_HEALTH_PERCENT: u64 = 60;
const THREAT_RADIUS_YARDS: f32 = 18.0;

pub fn is_rank(spell: u32) -> bool {
    RANKS.iter().any(|rank| rank.0 == spell)
}

pub fn safe_cost(snapshot: &Snapshot, spell: u32, player: EntityId, now_ms: u64) -> Option<u32> {
    let &(_, required_level, max_cost) = RANKS.iter().find(|rank| rank.0 == spell)?;
    let state = &snapshot.state;
    if state.session.character_guid != Some(player.0)
        || state.session.world_entry_revision.is_none()
        || state.capabilities.class_id != Some(9)
        || !state.capabilities.spells.contains(&spell)
        || state.desync.suspect
        || !crate::safety::player_can_do_stationary_work(snapshot)
    {
        return None;
    }
    let caster = state.entities.0.get(&player)?;
    if caster.kind != EntityKind::Player
        || !(required_level..=80).contains(&caster.level?)
        || caster.in_combat() != Some(false)
        || caster.mounted() != Some(false)
        || caster.power_type != Some(0)
    {
        return None;
    }
    let auras = state.auras.by_entity.get(&player)?;
    if auras.values().any(|aura| {
        aura.spell == wow_state::life::GHOST_AURA_SPELL_ID || aura.positive == Some(false)
    }) {
        return None;
    }
    let (mana, max_mana) = caster.power?;
    let (health, max_health) = caster.health?;
    let remaining = health.checked_sub(max_cost)?;
    if max_mana == 0
        || max_health == 0
        || health > max_health
        || u64::from(mana) * 100 > u64::from(max_mana) * MAX_MANA_PERCENT
        || remaining == 0
        || u64::from(remaining) * 100 < u64::from(max_health) * MIN_REMAINING_HEALTH_PERCENT
    {
        return None;
    }
    let position = state.position.player.filter(|p| p.point.is_finite())?;
    if super::engagement::survival_attacker(snapshot).is_some()
        || state.entities.0.values().any(|enemy| {
            matches!(enemy.kind, EntityKind::Unit | EntityKind::Player)
                && !enemy.is_dead()
                && (enemy.hostile || enemy.faction_reaction == FactionReaction::Hostile)
                && enemy.position.is_none_or(|other| {
                    other.map == position.map
                        && (!other.point.is_finite()
                            || other.point.distance(position.point) <= THREAT_RADIUS_YARDS)
                })
        })
    {
        return None;
    }
    check_spell_readiness(snapshot, spell, Some(player), now_ms).ok()?;
    Some(max_cost)
}

pub fn best_safe_rank(snapshot: &Snapshot, player: EntityId, now_ms: u64) -> Option<(u32, u32)> {
    RANKS.iter().rev().find_map(|&(spell, _, _)| {
        safe_cost(snapshot, spell, player, now_ms).map(|cost| (spell, cost))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{StateRevision, WorldPosition};
    use wow_state::{AuthoritativeState, entities::EntityState};

    fn caster() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(7);
        state.session.world_entry_revision = Some(StateRevision(1));
        state.position.player = Some(WorldPosition::default());
        state.capabilities.class_id = Some(9);
        state.capabilities.spells.extend([1454, 1455]);
        state
            .auras
            .by_entity
            .insert(EntityId(7), Default::default());
        state.entities.0.insert(
            EntityId(7),
            EntityState {
                id: EntityId(7),
                kind: EntityKind::Player,
                level: Some(16),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                health: Some((300, 400)),
                power_type: Some(0),
                power: Some((70, 200)),
                ..Default::default()
            },
        );
        state
    }

    fn choice(state: &AuthoritativeState) -> Option<(u32, u32)> {
        best_safe_rank(&Snapshot::from_state(state), EntityId(7), 1)
    }

    #[test]
    fn life_tap_preserves_post_cast_health_and_uses_a_safe_known_rank() {
        let mut state = caster();
        assert_eq!(choice(&state), Some((1454, 40)));
        state.entities.0.get_mut(&EntityId(7)).unwrap().health = Some((326, 400));
        assert_eq!(choice(&state), Some((1455, 86)));
        state.entities.0.get_mut(&EntityId(7)).unwrap().health = Some((279, 400));
        assert_eq!(choice(&state), None);
        state.entities.0.get_mut(&EntityId(7)).unwrap().health = Some((280, 400));
        state.capabilities.spell_cooldowns.insert(1454, 2);
        assert_eq!(choice(&state), None);
        state.capabilities.spell_cooldowns.clear();
        assert_eq!(choice(&state), Some((1454, 40)));
        state.entities.0.get_mut(&EntityId(7)).unwrap().power = Some((71, 200));
        assert_eq!(choice(&state), None);
    }

    #[test]
    fn life_tap_rejects_unknown_resources_unknown_combat_and_nearby_hostility() {
        let mut state = caster();
        state.entities.0.get_mut(&EntityId(7)).unwrap().health = None;
        assert_eq!(choice(&state), None);
        state = caster();
        state.entities.0.get_mut(&EntityId(7)).unwrap().power_type = None;
        assert_eq!(choice(&state), None);
        for flags in [None, Some(0x0008_0000)] {
            state = caster();
            state.entities.0.get_mut(&EntityId(7)).unwrap().unit_flags = flags;
            assert_eq!(choice(&state), None);
        }
        state = caster();
        let enemy = EntityId(8);
        state.entities.0.insert(
            enemy,
            EntityState {
                id: enemy,
                kind: EntityKind::Unit,
                faction_reaction: FactionReaction::Hostile,
                position: Some(WorldPosition::default()),
                ..Default::default()
            },
        );
        assert_eq!(choice(&state), None);
        state.entities.0.get_mut(&enemy).unwrap().health = Some((0, 100));
        assert_eq!(choice(&state), Some((1454, 40)));
        state.position.moving = true;
        assert_eq!(choice(&state), None);
    }
}
