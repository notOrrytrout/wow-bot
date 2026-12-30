use wow_domain::EntityId;
use wow_state::{
    Snapshot,
    capabilities::{OVERPOWER_SPELL, TASTE_FOR_BLOOD_PROC},
    entities::EntityState,
};

const OVERPOWER_DODGE_WINDOW_MS: u64 = 5_000; // AzerothCore REACTIVE_TIMER_START
const TASTE_FOR_BLOOD_MAX_MS: u32 = 9_000; // stock Spell.dbc proc 60503

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpellUnavailableReason {
    Unknown,
    UnknownMetadata,
    UnknownState,
    WrongClass,
    Cooldown,
    GlobalCooldown,
    CastInProgress,
    InsufficientPower,
    InsufficientRunes,
    MissingComboPoints,
    MissingReagent,
    MissingEquipment,
    RequirementNotMet,
    UnsupportedRequirement,
    TargetNotAuthoritative,
    NotInWorld,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpellUsePermit;

/// One fail-closed gate for class, cost, cooldown, resource, target, and DBC
/// requirements. Range and final command legality remain in engine validation.
pub fn check_spell_readiness(
    snapshot: &Snapshot,
    spell: u32,
    target: Option<EntityId>,
    now_ms: u64,
) -> Result<SpellUsePermit, SpellUnavailableReason> {
    check_spell_readiness_inner(snapshot, spell, target, now_ms, false)
}

/// Check only an explicitly known, verified travel form or fixed ground mount.
/// Its stock acquisition class is not a cast restriction; all actual spell
/// resource, form, cooldown, reagent, aura and target requirements still apply.
pub fn check_travel_spell_readiness(
    snapshot: &Snapshot,
    spell: u32,
    now_ms: u64,
) -> Result<SpellUsePermit, SpellUnavailableReason> {
    if !snapshot.state.capabilities.spells.contains(&spell) {
        return Err(SpellUnavailableReason::Unknown);
    }
    let verified = crate::combat::spells::travel_metadata()
        .is_some_and(|data| data.forms.contains_key(&spell))
        || crate::combat::spells::verified_mount_metadata(spell).is_some();
    if !verified {
        return Err(SpellUnavailableReason::UnknownMetadata);
    }
    check_spell_readiness_inner(snapshot, spell, None, now_ms, true)
}

fn check_spell_readiness_inner(
    snapshot: &Snapshot,
    spell: u32,
    target: Option<EntityId>,
    now_ms: u64,
    verified_known_travel: bool,
) -> Result<SpellUsePermit, SpellUnavailableReason> {
    if !snapshot.state.session.in_world {
        return Err(SpellUnavailableReason::NotInWorld);
    }
    if !snapshot.state.capabilities.spells.contains(&spell)
        && !snapshot.state.control.abilities.contains(&spell)
    {
        return Err(SpellUnavailableReason::Unknown);
    }
    let metadata =
        crate::combat::spells::metadata(spell).ok_or(SpellUnavailableReason::UnknownMetadata)?;
    if snapshot
        .state
        .capabilities
        .spell_cooldowns
        .get(&spell)
        .is_some_and(|ready_at| *ready_at > now_ms)
    {
        return Err(SpellUnavailableReason::Cooldown);
    }
    let player_id = check_shared_cast_readiness(snapshot, metadata.id, now_ms)?;
    let player = snapshot
        .state
        .entities
        .0
        .get(&player_id)
        .ok_or(SpellUnavailableReason::UnknownState)?;
    if !verified_known_travel {
        let class_id = snapshot
            .state
            .capabilities
            .class_id
            .ok_or(SpellUnavailableReason::UnknownState)?;
        if !metadata.classes.contains(&class_id) {
            return Err(SpellUnavailableReason::WrongClass);
        }
    }
    if let Some(target) = target {
        if target != player_id && !snapshot.state.entities.0.contains_key(&target) {
            return Err(SpellUnavailableReason::TargetNotAuthoritative);
        }
    } else if metadata.requirements.targets != 0 {
        return Err(SpellUnavailableReason::TargetNotAuthoritative);
    }

    check_power(snapshot, player_id, player, metadata)?;
    check_runes(snapshot, metadata)?;
    if spell == OVERPOWER_SPELL {
        let target = target.ok_or(SpellUnavailableReason::TargetNotAuthoritative)?;
        let state = &snapshot.state;
        if state.control.mover.is_some()
            || !player.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
            || !state.entities.0.get(&target).is_some_and(|unit| {
                unit.hostile && unit.health.is_some_and(|(hp, max)| hp > 0 && hp <= max)
            })
        {
            return Err(SpellUnavailableReason::RequirementNotMet);
        }
        let recent_dodge = state
            .capabilities
            .overpower_combo
            .is_some_and(|(victim, at)| {
                victim == target
                    && now_ms
                        .checked_sub(at)
                        .is_some_and(|age| age < OVERPOWER_DODGE_WINDOW_MS)
            });
        // 60503's stock SPELL_AURA_ABILITY_IGNORE_AURASTATE effect applies to
        // Overpower's family mask, so the proc does not need dodge combo points.
        let active_taste = !state.capabilities.taste_for_blood_consumed
            && state
                .auras
                .self_cast_auras(player_id, TASTE_FOR_BLOOD_PROC)
                .any(|aura| {
                    aura.positive == Some(true)
                        && aura
                            .remaining_ms
                            .is_some_and(|ms| ms <= TASTE_FOR_BLOOD_MAX_MS)
                        && aura.observed_at_ms.is_some_and(|at| now_ms >= at)
                        && aura
                            .remaining_at(now_ms)
                            .is_some_and(|remaining| remaining > 0)
                });
        if !recent_dodge && !active_taste {
            return Err(SpellUnavailableReason::MissingComboPoints);
        }
    } else if metadata.requires_combo_points {
        let target = target.ok_or(SpellUnavailableReason::UnknownState)?;
        let points = snapshot
            .state
            .capabilities
            .combo_points
            .get(&target)
            .ok_or(SpellUnavailableReason::UnknownState)?;
        if *points == 0 {
            return Err(SpellUnavailableReason::MissingComboPoints);
        }
    }
    check_reagents(snapshot, metadata)?;
    check_equipment(snapshot, metadata)?;
    check_form(player, metadata)?;
    check_aura_requirements(snapshot, player_id, player, target, metadata)?;
    if metadata.requirements.spell_focus != 0 || metadata.requirements.target_creature_type != 0 {
        return Err(SpellUnavailableReason::UnsupportedRequirement);
    }
    Ok(SpellUsePermit)
}

/// Check the global cooldown and active cast independently of the spell's own cooldown.
pub(crate) fn check_shared_cast_readiness(
    snapshot: &Snapshot,
    spell: u32,
    now_ms: u64,
) -> Result<EntityId, SpellUnavailableReason> {
    if global_cooldown_active(&snapshot.state.capabilities, spell, now_ms) {
        return Err(SpellUnavailableReason::GlobalCooldown);
    }

    let player_id = snapshot
        .state
        .session
        .character_guid
        .map(EntityId)
        .ok_or(SpellUnavailableReason::UnknownState)?;
    if snapshot
        .state
        .active_casts
        .get(&player_id)
        .is_some_and(|cast| cast.ends_at_ms == u64::MAX || cast.ends_at_ms > now_ms)
    {
        return Err(SpellUnavailableReason::CastInProgress);
    }
    Ok(player_id)
}

/// Test the observed global cooldown for this spell's category.
pub fn global_cooldown_active(
    capabilities: &wow_state::capabilities::CapabilityState,
    spell: u32,
    now_ms: u64,
) -> bool {
    let (Some(source), Some(started), Some(spell)) = (
        capabilities.global_cooldown_spell,
        capabilities.global_cooldown_started_at_ms,
        crate::combat::spells::metadata(spell),
    ) else {
        return false;
    };
    crate::combat::spells::metadata(source).is_some_and(|source_spell| {
        spell.global_cooldown.category != 0
            && source_spell.global_cooldown.category == spell.global_cooldown.category
            && started.saturating_add(u64::from(source_spell.global_cooldown.duration_ms)) > now_ms
    })
}

fn check_power(
    snapshot: &Snapshot,
    player_id: EntityId,
    player: &EntityState,
    spell: &crate::combat::spells::SpellMetadata,
) -> Result<(), SpellUnavailableReason> {
    check_power_with_reserve(snapshot, player_id, player, spell, 0)
}

/// Apply exactly the ordinary resource calculation while reserving mana for
/// other actions. Unknown modifiers must not be approximated by policy.
pub(super) fn has_mana_after_cast(
    snapshot: &Snapshot,
    player_id: EntityId,
    spell: &crate::combat::spells::SpellMetadata,
    reserve: u32,
) -> bool {
    spell.power_type == 0
        && snapshot
            .state
            .entities
            .0
            .get(&player_id)
            .is_some_and(|player| {
                player.power_type == Some(0)
                    && player.power.is_some_and(|(current, _)| current >= reserve)
                    && check_power_with_reserve(snapshot, player_id, player, spell, reserve).is_ok()
            })
}

fn check_power_with_reserve(
    snapshot: &Snapshot,
    player_id: EntityId,
    player: &EntityState,
    spell: &crate::combat::spells::SpellMetadata,
    reserve: u32,
) -> Result<(), SpellUnavailableReason> {
    let cost = &spell.cost;
    let has_cost = cost.base != 0
        || cost.percent != 0
        || cost.per_second != 0
        || cost.per_second_per_level != 0
        || cost.use_all_power;
    if !has_cost {
        return Ok(());
    }
    if has_matching_spell_cost_modifier(snapshot, player_id, spell) {
        return Err(SpellUnavailableReason::UnknownState);
    }
    if spell.power_type == 5 {
        return Ok(());
    }

    let (current, percent_base) = match spell.power_type {
        -2 => (
            player.health.ok_or(SpellUnavailableReason::UnknownState)?.0,
            if cost.percent != 0 {
                player
                    .base_health
                    .ok_or(SpellUnavailableReason::UnknownState)?
            } else {
                0
            },
        ),
        0 => (
            // A verified, known travel-form grant can be cast by a nonmana
            // hero only when the observed base-mana contribution is zero.
            // Evaluate every actual flat/percentage modifier below; a
            // positive final cost still fails against zero available mana.
            if crate::combat::spells::travel_metadata()
                .is_some_and(|data| data.forms.contains_key(&spell.id))
                && snapshot.state.capabilities.spells.contains(&spell.id)
                && player.power_type.is_some_and(|power| power != 0)
                && player.base_mana == Some(0)
                && reserve == 0
            {
                0
            } else {
                power_of_type(player, 0)?
            },
            if cost.percent != 0 {
                player
                    .base_mana
                    .ok_or(SpellUnavailableReason::UnknownState)?
            } else {
                0
            },
        ),
        1..=4 | 6 => {
            let (_, maximum) = power_pair_of_type(player, spell.power_type as u8)?;
            let current = power_of_type(player, spell.power_type as u8)?;
            (current, if cost.percent != 0 { maximum } else { 0 })
        }
        _ => return Err(SpellUnavailableReason::UnsupportedRequirement),
    };
    if cost.use_all_power {
        return (current > 0 && reserve == 0)
            .then_some(())
            .ok_or(SpellUnavailableReason::InsufficientPower);
    }

    let mut amount = i64::from(cost.base);
    if cost.percent != 0 {
        let percent_cost = u64::from(percent_base) * u64::from(cost.percent) / 100;
        amount += percent_cost as i64;
    }
    if cost.per_second != 0 || cost.per_second_per_level != 0 {
        let duration = spell
            .duration_ms
            .filter(|duration| *duration >= 0)
            .ok_or(SpellUnavailableReason::UnknownState)?;
        let ticks = u64::try_from(duration).unwrap_or_default().div_ceil(1000);
        let per_tick = u64::from(cost.per_second)
            + u64::from(cost.per_second_per_level)
                * u64::from(player.level.ok_or(SpellUnavailableReason::UnknownState)?);
        amount = amount
            .saturating_add(i64::try_from(ticks.saturating_mul(per_tick)).unwrap_or(i64::MAX));
    }

    let school = spell
        .school_mask
        .trailing_zeros()
        .try_into()
        .ok()
        .filter(|index: &usize| *index < 7)
        .ok_or(SpellUnavailableReason::UnknownMetadata)?;
    let flat_modifiers = player
        .power_cost_modifiers
        .ok_or(SpellUnavailableReason::UnknownState)?;
    let multipliers = player
        .power_cost_multipliers
        .ok_or(SpellUnavailableReason::UnknownState)?;
    let multiplier = multipliers[school];
    if !multiplier.is_finite() {
        return Err(SpellUnavailableReason::UnknownState);
    }
    amount = amount.saturating_add(i64::from(flat_modifiers[school]));

    if spell.requirements.attributes_ex4 & 0x00000400 != 0 {
        let speed_ms = if let Some(form) = player.shapeshift_form.filter(|form| *form != 0) {
            crate::combat::spells::shapeshift_form_metadata(form)
                .map(|form| form.attack_speed_ms)
                .ok_or(SpellUnavailableReason::UnknownMetadata)?
        } else {
            let attack_times = player
                .base_attack_time_ms
                .ok_or(SpellUnavailableReason::UnknownState)?;
            if spell.requirements.attributes_ex3 & 0x01000000 != 0 {
                attack_times[1]
            } else {
                attack_times[0]
            }
        };
        amount = amount.saturating_add(i64::from(speed_ms / 100));
    }

    amount = ((amount as f64) * (1.0 + f64::from(multiplier))).trunc() as i64;
    amount = amount.max(0);
    let current = i64::from(current);
    if current < amount.saturating_add(i64::from(reserve))
        || (spell.power_type == -2 && current == amount)
    {
        return Err(SpellUnavailableReason::InsufficientPower);
    }
    Ok(())
}

fn power_pair_of_type(
    player: &EntityState,
    power_type: u8,
) -> Result<(u32, u32), SpellUnavailableReason> {
    if player.power_type == Some(power_type) {
        return player.power.ok_or(SpellUnavailableReason::UnknownState);
    }
    Err(SpellUnavailableReason::UnknownState)
}

fn power_of_type(player: &EntityState, power_type: u8) -> Result<u32, SpellUnavailableReason> {
    Ok(power_pair_of_type(player, power_type)?.0)
}

fn has_matching_spell_cost_modifier(
    snapshot: &Snapshot,
    player: EntityId,
    spell: &crate::combat::spells::SpellMetadata,
) -> bool {
    snapshot
        .state
        .auras
        .spells(player)
        .iter()
        .filter_map(|aura| crate::combat::spells::metadata(*aura))
        .flat_map(|aura| &aura.cost_spell_modifiers)
        .any(|modifier| {
            modifier.family_flags.iter().all(|flags| *flags == 0)
                || modifier
                    .family_flags
                    .iter()
                    .zip(spell.family_flags)
                    .any(|(modifier, spell)| modifier & spell != 0)
        })
}

fn check_runes(
    snapshot: &Snapshot,
    spell: &crate::combat::spells::SpellMetadata,
) -> Result<(), SpellUnavailableReason> {
    let Some(cost) = spell.runes else {
        return Ok(());
    };
    // These legacy JSON labels preserve the raw SpellRuneCost index order.
    // Stock rune packets use 0=Blood, 1=Unholy, 2=Frost (and 3=Death);
    // compare raw indices, not the legacy names of the JSON keys.
    let required = [cost.blood, cost.frost, cost.unholy];
    if required.iter().all(|count| *count == 0) {
        return Ok(());
    }
    let runes = snapshot
        .state
        .capabilities
        .runes
        .as_ref()
        .ok_or(SpellUnavailableReason::UnknownState)?;
    if runes.len() != 6 {
        return Err(SpellUnavailableReason::UnknownState);
    }
    let mut available = [0u32; 4];
    for rune in runes.iter().filter(|rune| rune.ready) {
        let rune_type = usize::from(rune.rune_type);
        if rune_type >= available.len() {
            return Err(SpellUnavailableReason::UnknownState);
        }
        available[rune_type] += 1;
    }
    let mut death_shortfall = 0u64;
    for (rune_type, required) in required.into_iter().enumerate() {
        let supplied = available[rune_type].min(required);
        available[rune_type] -= supplied;
        death_shortfall += u64::from(required - supplied);
    }
    if u64::from(available[3]) < death_shortfall {
        return Err(SpellUnavailableReason::InsufficientRunes);
    }
    Ok(())
}

fn check_reagents(
    snapshot: &Snapshot,
    spell: &crate::combat::spells::SpellMetadata,
) -> Result<(), SpellUnavailableReason> {
    // Spell.dbc uses nonpositive reagent IDs for empty/sentinel slots.
    let reagents = spell
        .reagents
        .iter()
        .filter(|reagent| reagent.item > 0)
        .map(|reagent| (reagent.item as u32, reagent.count));
    crate::economy::inventory::has_item_quantities(snapshot, reagents)
        .then_some(())
        .ok_or(SpellUnavailableReason::MissingReagent)
}

fn check_equipment(
    snapshot: &Snapshot,
    spell: &crate::combat::spells::SpellMetadata,
) -> Result<(), SpellUnavailableReason> {
    let required = spell.equipment;
    if required.class_id < 0 {
        return Ok(());
    }
    if !snapshot.state.inventory.equipment_slots_authoritative {
        return Err(SpellUnavailableReason::UnknownState);
    }
    let usable = snapshot
        .state
        .inventory
        .equipped_items
        .values()
        .any(|item| {
            let Some(item) = crate::combat::spells::item_metadata(*item) else {
                return false;
            };
            if item.class_id != required.class_id as u32 {
                return false;
            }
            if required.subclass_mask > 0
                && required.subclass_mask as u32 & (1u32.checked_shl(item.subclass).unwrap_or(0))
                    == 0
            {
                return false;
            }
            required.inventory_mask <= 0
                || required.inventory_mask as u32
                    & (1u32.checked_shl(item.inventory_type).unwrap_or(0))
                    != 0
        });
    if usable {
        Ok(())
    } else {
        Err(SpellUnavailableReason::MissingEquipment)
    }
}

fn check_form(
    player: &EntityState,
    spell: &crate::combat::spells::SpellMetadata,
) -> Result<(), SpellUnavailableReason> {
    const NOT_SHAPESHIFTED: u32 = 0x0001_0000;
    const ALLOW_WHILE_NOT_SHAPESHIFTED: u32 = 0x0008_0000;
    const FORM_IS_STANCE: u32 = 0x1;
    const FORM_ONLY_CASTS_OWN_SPELLS: u32 = 0x400;
    let req = &spell.requirements;
    let not_shapeshifted = req.attributes & NOT_SHAPESHIFTED != 0;
    let has_restrictions = req.stance_mask != 0 || req.stance_exclude != 0 || not_shapeshifted;
    let Some(form) = player.shapeshift_form else {
        return if has_restrictions {
            Err(SpellUnavailableReason::UnknownState)
        } else {
            Ok(())
        };
    };
    let form_mask = if (1..=32).contains(&form) {
        1u32 << (form - 1)
    } else {
        0
    };
    if form_mask & req.stance_exclude != 0 {
        return Err(SpellUnavailableReason::RequirementNotMet);
    }
    if form_mask & req.stance_mask != 0 {
        return Ok(());
    }

    // Match AzerothCore CheckShapeshift: a nonzero form with the stance
    // flag (such as Battle Stance) still counts as unshifted for spell use.
    let flags = if form == 0 {
        FORM_IS_STANCE
    } else if let Some(form) = crate::combat::spells::shapeshift_form_metadata(form) {
        form.flags
    } else {
        return if has_restrictions {
            Err(SpellUnavailableReason::UnknownMetadata)
        } else {
            Ok(())
        };
    };
    let treated_as_shifted = flags & FORM_IS_STANCE == 0;
    let allow_unshifted = req.attributes_ex2 & ALLOW_WHILE_NOT_SHAPESHIFTED != 0;
    if (treated_as_shifted && (not_shapeshifted || req.stance_mask != 0))
        || (!treated_as_shifted && req.stance_mask != 0 && !allow_unshifted)
        || flags & FORM_ONLY_CASTS_OWN_SPELLS != 0
    {
        return Err(SpellUnavailableReason::RequirementNotMet);
    }
    Ok(())
}

fn check_aura_requirements(
    snapshot: &Snapshot,
    player: EntityId,
    player_state: &EntityState,
    target: Option<EntityId>,
    spell: &crate::combat::spells::SpellMetadata,
) -> Result<(), SpellUnavailableReason> {
    let requirements = &spell.requirements;
    if requirements.caster_aura_state != 0 || requirements.caster_aura_state_not != 0 {
        let state = player_state
            .aura_state
            .ok_or(SpellUnavailableReason::UnknownState)?;
        if state & requirements.caster_aura_state != requirements.caster_aura_state
            || state & requirements.caster_aura_state_not != 0
        {
            return Err(SpellUnavailableReason::RequirementNotMet);
        }
    }
    let player_auras = snapshot.state.auras.spells(player);
    if (requirements.caster_aura_spell != 0
        && !player_auras.contains(&requirements.caster_aura_spell))
        || (requirements.exclude_caster_aura_spell != 0
            && player_auras.contains(&requirements.exclude_caster_aura_spell))
    {
        return Err(SpellUnavailableReason::RequirementNotMet);
    }
    if requirements.target_aura_state != 0
        || requirements.target_aura_state_not != 0
        || requirements.target_aura_spell != 0
        || requirements.exclude_target_aura_spell != 0
    {
        let target = target.ok_or(SpellUnavailableReason::UnknownState)?;
        let target_state = snapshot
            .state
            .entities
            .0
            .get(&target)
            .ok_or(SpellUnavailableReason::UnknownState)?;
        if requirements.target_aura_state != 0 || requirements.target_aura_state_not != 0 {
            let state = target_state
                .aura_state
                .ok_or(SpellUnavailableReason::UnknownState)?;
            if state & requirements.target_aura_state != requirements.target_aura_state
                || state & requirements.target_aura_state_not != 0
            {
                return Err(SpellUnavailableReason::RequirementNotMet);
            }
        }
        let target_auras = snapshot.state.auras.spells(target);
        if (requirements.target_aura_spell != 0
            && !target_auras.contains(&requirements.target_aura_spell))
            || (requirements.exclude_target_aura_spell != 0
                && target_auras.contains(&requirements.exclude_target_aura_spell))
        {
            return Err(SpellUnavailableReason::RequirementNotMet);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::WorldPosition;
    use wow_state::{
        AuthoritativeState,
        capabilities::RuneState,
        entities::{EntityKind, EntityState},
    };

    fn make_state(spell: u32, class: u8, power_type: u8, power: u32) -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.capabilities.class_id = Some(class);
        state.capabilities.spells.insert(spell);
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                kind: EntityKind::Player,
                power_type: Some(power_type),
                power: Some((power, 100)),
                health: Some((100, 100)),
                base_health: Some(100),
                base_mana: Some(100),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.0; 7]),
                shapeshift_form: Some(0),
                aura_state: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            EntityId(9),
            EntityState {
                id: EntityId(9),
                kind: EntityKind::Unit,
                position: Some(WorldPosition::default()),
                aura_state: Some(0),
                ..Default::default()
            },
        );
        state
    }

    #[test]
    fn catalog_contains_spell_costs_and_requirements_for_every_class() {
        for class in [1, 2, 3, 4, 5, 6, 7, 8, 9, 11] {
            assert!(
                crate::combat::spells::metadata(686).is_some_and(|spell| !spell.classes.is_empty())
            );
            assert!(
                crate::combat::selector::supported_class_trees()
                    .any(|(policy_class, _, _)| policy_class == class)
            );
        }
        assert!(
            crate::combat::spells::metadata(45477)
                .is_some_and(|spell| spell.runes.is_some_and(|runes| runes.unholy != 0))
        );
        assert!(
            crate::combat::spells::metadata(48577).is_some_and(|spell| spell.requires_combo_points)
        );
    }

    #[test]
    fn unrelated_global_cooldown_does_not_block_off_gcd_spells() {
        // Counterspell has no start-recovery category; Fireball does.
        let off_gcd = 2139;
        let on_gcd = 133;
        let mut state = make_state(off_gcd, 8, 0, 100);
        state.capabilities.spells.insert(on_gcd);
        state.capabilities.global_cooldown_spell = Some(on_gcd);
        state.capabilities.global_cooldown_started_at_ms = Some(100);
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            crate::combat::spells::metadata(off_gcd)
                .unwrap()
                .global_cooldown
                .category,
            0
        );
        assert!(check_spell_readiness(&snapshot, off_gcd, Some(EntityId(9)), 101).is_ok());
        assert_eq!(
            check_spell_readiness(&snapshot, on_gcd, Some(EntityId(9)), 101),
            Err(SpellUnavailableReason::GlobalCooldown)
        );
    }

    #[test]
    fn oversized_power_cost_does_not_wrap_or_become_payable_at_maximum_power() {
        let mut spell = crate::combat::spells::metadata(686).unwrap().clone();
        let mut state = make_state(spell.id, 9, 0, u32::MAX);
        let player = state.entities.0.get_mut(&EntityId(1)).unwrap();
        player.base_mana = Some(u32::MAX);
        player.level = Some(u32::MAX);
        spell.duration_ms = Some(i32::MAX);
        spell.cost.base = u32::MAX;
        spell.cost.percent = u32::MAX;
        spell.cost.per_second_per_level = u32::MAX;
        let snapshot = Snapshot::from_state(&state);
        assert_eq!(
            check_power(
                &snapshot,
                EntityId(1),
                snapshot.state.entities.0.get(&EntityId(1)).unwrap(),
                &spell
            ),
            Err(SpellUnavailableReason::InsufficientPower)
        );
    }

    #[test]
    fn repeated_spell_reagent_rows_require_the_combined_quantity() {
        let mut state = make_state(6202, 9, 0, 100);
        state.inventory.items.insert(6265, 3);
        let mut spell = crate::combat::spells::metadata(6202).unwrap().clone();
        spell.reagents = vec![
            crate::combat::spells::ReagentCost {
                item: 6265,
                count: 2
            };
            2
        ];
        assert_eq!(
            check_reagents(&Snapshot::from_state(&state), &spell),
            Err(SpellUnavailableReason::MissingReagent)
        );
        state.inventory.items.insert(6265, 4);
        assert_eq!(
            check_reagents(&Snapshot::from_state(&state), &spell),
            Ok(())
        );
    }

    #[test]
    fn healthstone_readiness_ignores_spell_dbc_empty_reagent_slots() {
        let mut state = make_state(6202, 9, 0, 100);
        state.inventory.items.insert(6265, 1);
        assert!(
            check_spell_readiness(
                &Snapshot::from_state(&state),
                6202,
                Some(EntityId(1)),
                u64::MAX,
            )
            .is_ok()
        );
    }

    #[test]
    fn costs_cooldowns_and_unknown_required_state_fail_closed() {
        let mut state = make_state(686, 9, 0, 100);
        let mut snapshot = Snapshot::from_state(&state);
        assert!(check_spell_readiness(&snapshot, 686, Some(EntityId(9)), u64::MAX).is_ok());
        state.entities.0.get_mut(&EntityId(1)).unwrap().base_mana = Some(1000);
        state.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((0, 100));
        assert_eq!(
            check_spell_readiness(
                &Snapshot::from_state(&state),
                686,
                Some(EntityId(9)),
                u64::MAX
            ),
            Err(SpellUnavailableReason::InsufficientPower)
        );
        state.entities.0.get_mut(&EntityId(1)).unwrap().power = Some((100, 100));
        state.capabilities.spell_cooldowns.insert(686, u64::MAX);
        assert_eq!(
            check_spell_readiness(&Snapshot::from_state(&state), 686, Some(EntityId(9)), 1),
            Err(SpellUnavailableReason::Cooldown)
        );
        state.capabilities.spell_cooldowns.clear();
        state.capabilities.runes = Some(vec![RuneState {
            rune_type: 0,
            ready: true,
        }]);
        snapshot = Snapshot::from_state(&state);
        assert_eq!(
            check_spell_readiness(&snapshot, 686, Some(EntityId(77)), 1),
            Err(SpellUnavailableReason::TargetNotAuthoritative)
        );
    }

    #[test]
    fn readiness_blocks_a_new_spell_while_the_player_is_casting() {
        let mut state = make_state(686, 9, 0, 100);
        state.active_casts.insert(
            EntityId(1),
            wow_state::ActiveCastState {
                spell: 172,
                started_at_ms: 1_000,
                ends_at_ms: 4_000,
            },
        );

        assert_eq!(
            check_spell_readiness(&Snapshot::from_state(&state), 686, Some(EntityId(9)), 2_000),
            Err(SpellUnavailableReason::CastInProgress)
        );
        assert!(
            check_spell_readiness(&Snapshot::from_state(&state), 686, Some(EntityId(9)), 4_000)
                .is_ok()
        );
    }

    #[test]
    fn rune_combo_form_reagent_and_equipment_gates_use_authoritative_state() {
        let dk_spell = 45477;
        let mut state = make_state(dk_spell, 6, 6, 100);
        let mut snap = Snapshot::from_state(&state);
        assert_eq!(
            check_spell_readiness(&snap, dk_spell, Some(EntityId(9)), u64::MAX),
            Err(SpellUnavailableReason::UnknownState)
        );
        state.capabilities.runes = Some(vec![
            RuneState {
                rune_type: 0,
                ready: true,
            },
            RuneState {
                rune_type: 0,
                ready: true,
            },
            RuneState {
                rune_type: 0,
                ready: true,
            },
            RuneState {
                rune_type: 1,
                ready: true,
            },
            RuneState {
                rune_type: 2,
                ready: true,
            },
            RuneState {
                rune_type: 1,
                ready: true,
            },
        ]);
        snap = Snapshot::from_state(&state);
        assert!(check_spell_readiness(&snap, dk_spell, Some(EntityId(9)), u64::MAX).is_ok());

        let finisher = 48577;
        state = make_state(finisher, 11, 3, 100);
        state
            .entities
            .0
            .get_mut(&EntityId(1))
            .unwrap()
            .shapeshift_form = Some(1);
        assert_eq!(
            check_spell_readiness(
                &Snapshot::from_state(&state),
                finisher,
                Some(EntityId(9)),
                u64::MAX
            ),
            Err(SpellUnavailableReason::UnknownState)
        );
        state.capabilities.combo_points.insert(EntityId(9), 0);
        assert_eq!(
            check_spell_readiness(
                &Snapshot::from_state(&state),
                finisher,
                Some(EntityId(9)),
                u64::MAX
            ),
            Err(SpellUnavailableReason::MissingComboPoints)
        );
        state.capabilities.combo_points.insert(EntityId(9), 2);
        assert!(
            check_spell_readiness(
                &Snapshot::from_state(&state),
                finisher,
                Some(EntityId(9)),
                u64::MAX
            )
            .is_ok()
        );
    }
}
