//! Single cast on the current diseased target, with a conservative stock
//! area scan. Neither the plan nor the cast request proves disease spread.
use std::collections::BTreeSet;
use wow_domain::{EntityId, time::Millis};
use wow_state::{
    Snapshot,
    entities::{EntityKind, EntityState, FactionReaction},
};

use super::{
    engagement, readiness,
    selector::{
        DeathKnightDisease, death_knight_disease_target, in_known_hostile_range,
        owned_disease_remaining,
    },
};

pub const PESTILENCE: u32 = 50842;
const BASE_RADIUS_YARDS: f32 = 10.;
const MAX_STOCK_RADIUS_YARDS: f32 = 15.; // 10 + Glyph of Pestilence (59309)
const POSITION_PAD_YARDS: f32 = 2.;
const MAX_SECONDARY_UNITS: usize = 4;
// Stock nonattackable, player-controlled, immune to players, pacified,
// stunned, confused, fleeing, and not-selectable UnitFlags.
const UNSAFE_FLAGS: u32 =
    0x2 | 0x8 | 0x80 | 0x100 | 0x1_0000 | 0x2_0000 | 0x4_0000 | 0x40_0000 | 0x80_0000 | 0x200_0000;
const CAST_CONTROL_FLAGS: u32 = 0x2000 | 0x2_0000 | 0x4_0000 | 0x40_0000 | 0x80_0000;
const ROOTED_MOVEMENT: u32 = 0x0000_0800;

#[derive(Debug)]
pub struct SpreadPlan {
    /// Recipients that could receive the cast, even at the outer edge of
    /// its footprint. Block another initial attempt for those disease pairs.
    pub possible_applications: Vec<(EntityId, DeathKnightDisease)>,
}

pub fn plan_pestilence(
    snapshot: &Snapshot,
    source: EntityId,
    now: Millis,
    mut can_attempt: impl FnMut(EntityId, DeathKnightDisease) -> bool,
) -> Option<SpreadPlan> {
    let state = &snapshot.state;
    if !death_knight_disease_target(snapshot, source)
        || !crate::safety::player_can_do_stationary_work(snapshot)
    {
        return None;
    }
    let player = EntityId(state.session.character_guid?);
    let caster = state.entities.0.get(&player)?;
    let (hp, max_hp) = caster.health?;
    let source_unit = state.entities.0.get(&source)?;
    let (source_hp, source_max_hp) = source_unit.health?;
    let center = source_unit.position?;
    let protected = engagement::protected_guids(snapshot);
    if caster.in_combat() != Some(true)
        || caster
            .unit_flags
            .is_none_or(|flags| flags & CAST_CONTROL_FLAGS != 0)
        || caster.mounted() != Some(false)
        || u64::from(hp) * 100 < u64::from(max_hp) * 60
        || u64::from(source_hp) * 5 < u64::from(source_max_hp)
        || !center.point.is_finite()
        || !in_known_hostile_range(snapshot, source_unit, PESTILENCE)
        || !safe_engaged_npc(snapshot, &protected, source, source_unit)
        || readiness::check_spell_readiness(snapshot, PESTILENCE, Some(source), now.0).is_err()
    {
        return None;
    }
    let diseases: Vec<_> = DeathKnightDisease::BOTH
        .into_iter()
        .filter(|disease| {
            owned_disease_remaining(snapshot, source, disease.aura(), now.0)
                .is_some_and(|remaining| remaining >= 3_000)
        })
        .collect();
    if diseases.is_empty() {
        return None;
    }

    let mut has_inner_recipient = false;
    let mut possible_applications = Vec::new();
    let mut secondary_count = 0;
    for (&id, unit) in &state.entities.0 {
        if id == source
            || id == player
            || unit.is_dead()
            || unit.kind == EntityKind::GameObject
            // Quest-list placeholders are not projected world units.
            || (unit.kind == EntityKind::Unknown && !unit.hostile
                && unit.position.is_none() && unit.health.is_none() && unit.combat_reach_yards.is_none())
            || (!unit.hostile
                && (protected.contains(&id) || unit.faction_reaction == FactionReaction::Friendly))
        {
            continue;
        }
        // A potentially attackable object with unknown geometry is not
        // equivalent to one outside the footprint.
        let at = unit.position?;
        if at.map != center.map {
            continue;
        }
        if !at.point.is_finite() {
            return None;
        }
        let reach = if unit.kind == EntityKind::Player {
            0.
        } else {
            unit.combat_reach_yards
                .filter(|reach| reach.is_finite() && *reach >= 0.)?
        };
        let distance = center.point.distance(at.point);
        if distance > MAX_STOCK_RADIUS_YARDS + reach + POSITION_PAD_YARDS {
            continue;
        }
        secondary_count += 1;
        if secondary_count > MAX_SECONDARY_UNITS
            || !safe_engaged_npc(snapshot, &protected, id, unit)
        {
            return None;
        }
        for &disease in &diseases {
            if !can_attempt(id, disease) || has_usable_disease(snapshot, id, player, disease, now) {
                continue;
            }
            possible_applications.push((id, disease));
            // Demand a beneficiary inside the base radius; don't rely on
            // a glyph, an extended hitbox, or the padding to reach it.
            has_inner_recipient |= distance <= BASE_RADIUS_YARDS;
        }
    }
    has_inner_recipient.then_some(SpreadPlan {
        possible_applications,
    })
}

fn safe_engaged_npc(
    snapshot: &Snapshot,
    protected: &BTreeSet<EntityId>,
    id: EntityId,
    unit: &EntityState,
) -> bool {
    unit.kind == EntityKind::Unit
        && unit.hostile
        && unit.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
        && unit.in_combat() == Some(true)
        && unit
            .unit_flags
            .is_some_and(|flags| flags & UNSAFE_FLAGS == 0)
        && !unit
            .movement_flags
            .is_some_and(|flags| flags & ROOTED_MOVEMENT != 0)
        && unit
            .target
            .is_some_and(|victim| protected.contains(&victim))
        && snapshot.state.auras.by_entity.get(&id).is_none_or(|auras| {
            // Keep the narrow stock diseases safe to coexist with. An
            // unclassified debuff might be breakable control, so don't guess.
            auras.values().all(|aura| {
                aura.positive == Some(true)
                    || matches!(
                        aura.spell,
                        55078 | 55095 | 50508..=50510 | 51726 | 51734 | 51735
                    )
            })
        })
}

fn has_usable_disease(
    snapshot: &Snapshot,
    target: EntityId,
    player: EntityId,
    disease: DeathKnightDisease,
    now: Millis,
) -> bool {
    snapshot
        .state
        .auras
        .by_entity
        .get(&target)
        .is_some_and(|auras| {
            auras.values().any(|aura| {
                aura.spell == disease.aura()
                    && aura.caster.is_none_or(|caster| caster == player)
                    && aura
                        .observed_at_ms
                        .filter(|at| *at <= now.0)
                        .and_then(|_| aura.remaining_at(now.0))
                        .is_none_or(|remaining| remaining >= 2_000)
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use DeathKnightDisease::FrostFever;
    use wow_domain::{Vec3, WorldPosition};
    use wow_state::{AuthoritativeState, auras::AuraInstance, capabilities::RuneState};

    const PLAYER: EntityId = EntityId(1);
    const SOURCE: EntityId = EntityId(2);
    const ADD: EntityId = EntityId(3);
    const BYSTANDER: EntityId = EntityId(4);

    fn npc(id: EntityId, x: f32) -> EntityState {
        EntityState {
            id,
            kind: EntityKind::Unit,
            position: Some(WorldPosition {
                point: Vec3::new(x, 0., 0.),
                ..Default::default()
            }),
            combat_reach_yards: Some(1.5),
            unit_flags: Some(0x8_0000),
            health: Some((90, 100)),
            hostile: true,
            target: Some(PLAYER),
            ..Default::default()
        }
    }

    fn encounter() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(PLAYER.0);
        state.position.player = Some(WorldPosition::default());
        state.capabilities.class_id = Some(6);
        state.capabilities.spells.insert(PESTILENCE);
        state.capabilities.runes = Some(
            [0, 0, 1, 1, 2, 2]
                .into_iter()
                .map(|rune_type| RuneState {
                    rune_type,
                    ready: true,
                })
                .collect(),
        );
        state.entities.0.insert(
            PLAYER,
            EntityState {
                id: PLAYER,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                power_type: Some(6),
                power: Some((100, 1000)),
                shapeshift_form: Some(0),
                unit_flags: Some(0x8_0000),
                mount_display_id: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(SOURCE, npc(SOURCE, 4.));
        state.entities.0.insert(ADD, npc(ADD, 12.));
        sample(&mut state, SOURCE, 55095, PLAYER, 10_000);
        state
    }

    fn sample(
        state: &mut AuthoritativeState,
        id: EntityId,
        spell: u32,
        caster: EntityId,
        remaining: u32,
    ) {
        state.auras.by_entity.entry(id).or_default().insert(
            0,
            AuraInstance {
                slot: 0,
                spell,
                positive: Some(false),
                caster: Some(caster),
                max_duration_ms: Some(15_000),
                remaining_ms: Some(remaining),
                observed_at_ms: Some(100),
            },
        );
    }

    fn plan(state: &AuthoritativeState) -> Option<SpreadPlan> {
        plan_pestilence(&Snapshot::from_state(state), SOURCE, Millis(100), |_, _| {
            true
        })
    }

    #[test]
    fn pestilence_uses_owned_live_disease_and_an_inner_recipient() {
        let mut state = encounter();
        assert_eq!(
            plan(&state).unwrap().possible_applications,
            vec![(ADD, FrostFever)]
        );
        sample(&mut state, ADD, 55095, PLAYER, 15_000);
        assert!(plan(&state).is_none(), "nothing useful to spread");
        state.auras.by_entity.remove(&ADD);
        state
            .entities
            .0
            .get_mut(&ADD)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 16.;
        assert!(plan(&state).is_none(), "don't assume the optional glyph");
        state
            .entities
            .0
            .get_mut(&ADD)
            .unwrap()
            .position
            .as_mut()
            .unwrap()
            .point
            .x = 12.;
        sample(&mut state, SOURCE, 55095, BYSTANDER, 15_000);
        assert!(
            plan(&state).is_none(),
            "another caster's disease can't spread"
        );
        sample(&mut state, SOURCE, 55095, PLAYER, 1000);
        assert!(
            plan(&state).is_none(),
            "vulnerable to expiring before it lands"
        );
        sample(&mut state, SOURCE, 55095, PLAYER, 10_000);
        for rune in state.capabilities.runes.as_mut().unwrap() {
            rune.ready = rune.rune_type != 0;
        }
        assert!(
            plan(&state).is_none(),
            "Pestilence needs a blood or death rune"
        );
    }

    #[test]
    fn pestilence_blocks_unengaged_neutral_and_large_units_in_the_glyph_envelope() {
        let mut state = encounter();
        let mut neutral = npc(BYSTANDER, 25.);
        neutral.hostile = false;
        neutral.faction_reaction = FactionReaction::Neutral;
        neutral.target = None;
        neutral.unit_flags = Some(0);
        state.entities.0.insert(BYSTANDER, neutral);
        assert!(plan(&state).is_some(), "a known distant neutral is outside");
        let neutral = state.entities.0.get_mut(&BYSTANDER).unwrap();
        neutral.combat_reach_yards = Some(6.);
        assert!(
            plan(&state).is_none(),
            "large combat reach can enter the footprint"
        );
        let neutral = state.entities.0.get_mut(&BYSTANDER).unwrap();
        neutral.combat_reach_yards = Some(1.);
        neutral.position.as_mut().unwrap().point.x = 20.;
        assert!(plan(&state).is_none(), "must include the glyphed radius");
        let neutral = state.entities.0.get_mut(&BYSTANDER).unwrap();
        neutral.position.as_mut().unwrap().point.x = 25.;
        neutral.combat_reach_yards = None;
        assert!(
            plan(&state).is_none(),
            "unknown reach is not outside by assumption"
        );
    }

    #[test]
    fn pestilence_does_not_break_observed_control_or_refresh_after_silence() {
        let mut state = encounter();
        let mut third = npc(BYSTANDER, 18.);
        third.unit_flags = Some(0x0008_0000 | 0x0040_0000); // confused
        state.entities.0.insert(BYSTANDER, third);
        assert!(
            plan(&state).is_none(),
            "one controlled mob blocks the whole area cast"
        );
        state.entities.0.get_mut(&BYSTANDER).unwrap().unit_flags = Some(0x0008_0000);
        sample(&mut state, BYSTANDER, 118, PLAYER, 5_000); // Polymorph
        assert!(
            plan(&state).is_none(),
            "respect control from aura evidence too"
        );
        state.auras.by_entity.remove(&BYSTANDER);
        let initial = plan(&state).unwrap();
        assert_eq!(
            initial.possible_applications,
            vec![(ADD, FrostFever), (BYSTANDER, FrostFever)]
        );
        assert!(
            plan_pestilence(
                &Snapshot::from_state(&state),
                SOURCE,
                Millis(100),
                |target, disease| !initial.possible_applications.contains(&(target, disease))
            )
            .is_none()
        );
    }
}
