//! Conservative stock support totems. Keep damage and emergency utility
//! outside this policy; a nearby name is not proof of slot ownership.
use wow_domain::{EntityId, distance::Yards, time::Millis};
use wow_state::{Snapshot, entities::EntityKind, totems::TotemSlot};

use super::{engagement, readiness, spells};

use TotemSlot::{Air, Earth, Fire, Water};

const STONESKIN: &[u32] = &[
    58753, 58751, 25509, 25508, 10408, 10407, 10406, 8155, 8154, 8071,
];
const STRENGTH: &[u32] = &[58643, 57622, 25528, 25361, 10442, 8161, 8160, 8075];
const MANA_SPRING: &[u32] = &[58774, 58773, 58771, 25570, 10497, 10496, 10495, 5675];
const FLAMETONGUE: &[u32] = &[58656, 58652, 58649, 25557, 16387, 10526, 8249, 8227];
const WRATH: &[u32] = &[57722, 57721, 57720, 30706];
const AIR_WRATH: &[u32] = &[3738];
const WINDFURY: &[u32] = &[8512];

type Preference = (TotemSlot, &'static [&'static [u32]]);
const ELEMENTAL: &[Preference] = &[
    (Fire, &[WRATH, FLAMETONGUE]),
    (Air, &[AIR_WRATH]),
    (Water, &[MANA_SPRING]),
    (Earth, &[STONESKIN, STRENGTH]),
];
const ENHANCEMENT: &[Preference] = &[
    (Earth, &[STRENGTH, STONESKIN]),
    (Air, &[WINDFURY]),
    (Water, &[MANA_SPRING]),
    (Fire, &[FLAMETONGUE]),
];
const RESTORATION: &[Preference] = &[
    (Water, &[MANA_SPRING]),
    (Air, &[AIR_WRATH]),
    (Earth, &[STONESKIN, STRENGTH]),
    (Fire, &[FLAMETONGUE]),
];
const BASELINE: &[Preference] = &[(Earth, &[STONESKIN, STRENGTH]), (Water, &[MANA_SPRING])];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SupportTotem {
    pub slot: TotemSlot,
    pub spell: u32,
    pub vacant_revision: u64,
}

pub fn select_support_totem(
    snapshot: &Snapshot,
    enemy: EntityId,
    now: Millis,
    mut accepts: impl FnMut(TotemSlot, u64) -> bool,
) -> Option<SupportTotem> {
    let state = &snapshot.state;
    if !state.session.in_world
        || state.capabilities.class_id != Some(7)
        || state.desync.suspect
        || !crate::safety::player_can_do_stationary_work(snapshot)
    {
        return None;
    }
    let player = EntityId(state.session.character_guid?);
    let caster = state.entities.0.get(&player)?;
    let (health, max_health) = caster.health?;
    let (mana, max_mana) = caster.power?;
    if caster.in_combat() != Some(true)
        || caster.mounted() != Some(false)
        || max_health == 0
        || health > max_health
        || u64::from(health) * 100 < u64::from(max_health) * 60
        || caster.power_type != Some(0)
        || max_mana == 0
        || mana > max_mana
    {
        return None;
    }
    let threat = state.entities.0.get(&enemy)?;
    let (enemy_health, enemy_max) = threat.health?;
    let distance = Yards::between_world(state.position.player?, threat.position?)?.0;
    if threat.kind != EntityKind::Unit
        || !threat.hostile
        || enemy_max == 0
        || enemy_health > enemy_max
        || u64::from(enemy_health) * 2 < u64::from(enemy_max)
        || distance > 20.
        || !engagement::is_attacking_player_or_group(snapshot, enemy)
    {
        return None;
    }

    let priorities = match state.capabilities.specialization_tree {
        Some(0) => ELEMENTAL,
        Some(1) => ENHANCEMENT,
        Some(2) => RESTORATION,
        _ => BASELINE,
    };
    // Keep at least 30% of observed maximum mana for heals and interrupts.
    let reserve = (u64::from(max_mana) * 30).div_ceil(100) as u32;
    for &(slot, families) in priorities {
        let Some(vacant_revision) = state.totems.vacant_revision_at(slot, now) else {
            continue;
        };
        if !accepts(slot, vacant_revision) || !has_totem_tool(snapshot, slot) {
            continue;
        }
        for family in families {
            // The tables contain summon spells only, not their triggered auras.
            let Some(&spell) = family
                .iter()
                .find(|id| state.capabilities.spells.contains(id))
            else {
                continue;
            };
            let Some(metadata) = spells::metadata(spell) else {
                continue;
            };
            if metadata.attack_spell
                || metadata.cast_time_ms != Some(0)
                || metadata.requirements.targets != 0
                || !readiness::has_mana_after_cast(snapshot, player, metadata, reserve)
                || readiness::check_spell_readiness(snapshot, spell, None, now.0).is_err()
            {
                continue;
            }
            return Some(SupportTotem {
                slot,
                spell,
                vacant_revision,
            });
        }
    }
    None
}

fn has_totem_tool(snapshot: &Snapshot, slot: TotemSlot) -> bool {
    const EARTHEN_RING: u32 = 46978;
    let element = match slot {
        Earth => 5175,
        Fire => 5176,
        Water => 5177,
        Air => 5178,
    };
    let inv = &snapshot.state.inventory;
    [element, EARTHEN_RING]
        .iter()
        .any(|&id| inv.carried_count(id).is_some_and(|n| n != 0))
        || (inv.equipment_slots_authoritative && inv.equipped_items.get(&17) == Some(&EARTHEN_RING))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{Vec3, WorldPosition};
    use wow_state::{
        AuthoritativeState, ProtocolObservation, entities::EntityState, reduce, totems::OwnedTotem,
    };

    const OWNER: EntityId = EntityId(10);
    const ENEMY: EntityId = EntityId(20);

    fn fight() -> AuthoritativeState {
        let mut state = AuthoritativeState::default();
        reduce(
            &mut state,
            ProtocolObservation::EnteredWorld {
                character_guid: OWNER.0,
                position: Some(WorldPosition::default()),
            },
        );
        state.capabilities.class_id = Some(7);
        state.capabilities.specialization_tree = Some(1);
        state.capabilities.spells.extend([8075, 58643, 5675]);
        state.inventory.totals_authoritative = true;
        state.inventory.items.insert(5175, 1);
        state.entities.0.insert(
            OWNER,
            EntityState {
                id: OWNER,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                power: Some((1_000, 1_000)),
                base_mana: Some(1_000),
                power_type: Some(0),
                power_cost_modifiers: Some([0; 7]),
                power_cost_multipliers: Some([0.0; 7]),
                unit_flags: Some(0x0008_0000),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            ENEMY,
            EntityState {
                id: ENEMY,
                kind: EntityKind::Unit,
                health: Some((80, 100)),
                unit_flags: Some(0x0008_0000),
                target: Some(OWNER),
                hostile: true,
                position: Some(WorldPosition {
                    point: Vec3::new(4., 0., 0.),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        state
    }

    fn observe_totem(state: &mut AuthoritativeState, guid: u64, expires_at: u64) {
        reduce(
            state,
            ProtocolObservation::OwnedTotemCreated {
                owner: OWNER,
                totem: OwnedTotem {
                    slot: Earth,
                    guid: EntityId(guid),
                    spell: 8071,
                    observed_at: Millis(1),
                    expires_at: Millis(expires_at),
                },
            },
        );
    }

    fn pick(state: &AuthoritativeState, now: u64) -> Option<SupportTotem> {
        select_support_totem(&Snapshot::from_state(state), ENEMY, Millis(now), |_, _| {
            true
        })
    }

    #[test]
    fn support_totem_preserves_manual_slot_and_selects_best_known_rank_after_expiry() {
        let mut state = fight();
        assert_eq!(pick(&state, 2), None, "login can resume an occupied slot");
        observe_totem(&mut state, 100, 10);
        assert_eq!(pick(&state, 9), None);
        let plan = pick(&state, 10).unwrap();
        assert_eq!((plan.slot, plan.spell), (Earth, 58643));
        assert!(
            select_support_totem(
                &Snapshot::from_state(&state),
                ENEMY,
                Millis(10),
                |slot, rev| (slot, rev) != (plan.slot, plan.vacant_revision)
            )
            .is_none()
        );
        reduce(
            &mut state,
            ProtocolObservation::AutoRepeatCancelled {
                owner: OWNER,
                unit: EntityId(100),
            },
        );
        assert_ne!(
            pick(&state, 11).unwrap().vacant_revision,
            plan.vacant_revision
        );
    }

    #[test]
    fn support_totem_needs_known_same_map_range() {
        let mut state = fight();
        observe_totem(&mut state, 100, 10);
        let owner_position = state.position.player.unwrap();
        for (map, point, expected) in [
            (owner_position.map, Vec3::new(20.0, 0.0, 0.0), true),
            (owner_position.map, Vec3::new(20.1, 0.0, 0.0), false),
            (owner_position.map, Vec3::new(0.0, f32::NAN, 0.0), false),
            (owner_position.map + 1, Vec3::default(), false),
        ] {
            state.entities.0.get_mut(&ENEMY).unwrap().position = Some(WorldPosition {
                map,
                point,
                ..owner_position
            });
            assert_eq!(pick(&state, 10).is_some(), expected);
        }
    }

    #[test]
    fn support_totem_requires_a_tool_and_reserves_mana_after_actual_modifiers() {
        let mut state = fight();
        observe_totem(&mut state, 100, 10);
        state.inventory.totals_authoritative = false;
        assert_eq!(pick(&state, 10), None);
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(17, 46978);
        let player = state.entities.0.get_mut(&OWNER).unwrap();
        player.power = Some((400, 1_000));
        assert!(pick(&state, 10).is_some());
        // Extra costs must be included in the reserve, not merely in whether
        // the spell is affordable at all.
        let player = state.entities.0.get_mut(&OWNER).unwrap();
        player.power_cost_modifiers = Some([1; 7]);
        assert_eq!(pick(&state, 10), None);
        let player = state.entities.0.get_mut(&OWNER).unwrap();
        player.power_cost_modifiers = Some([0; 7]);
        state.entities.0.get_mut(&ENEMY).unwrap().target = Some(EntityId(999));
        assert_eq!(pick(&state, 10), None, "no pre-pull spending");
    }
}
