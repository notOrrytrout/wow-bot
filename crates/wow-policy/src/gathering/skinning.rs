use super::resource::{has_observed_tool_category, safe_to_gather};
use wow_domain::{EntityId, gathering::*};
use wow_state::{Snapshot, entities::EntityKind};

pub fn ready_skinning_spell(snapshot: &Snapshot, target: EntityId) -> Option<(u32, f32)> {
    let state = &snapshot.state;
    let corpse = state.entities.0.get(&target)?;
    let from = state.position.player?;
    let to = corpse.position?;
    let skill = i32::from(state.professions.skill(SKINNING_SKILL));
    let level = i32::try_from(corpse.level?).ok()?;
    let level = (1..=255).contains(&level).then_some(level)?;
    let required_skill = if skill < 100 {
        (level - 10) * 10
    } else {
        level * 5
    };
    // Creature::AllLootRemovedFromCorpse publishes this bit after stock
    // corpse loot was taken. Other professions share it on special corpses.
    const SKINNABLE: u32 = 0x0400_0000;
    if target.0 == 0
        || corpse.kind != EntityKind::Unit
        || !corpse.is_dead()
        || !corpse
            .unit_flags
            .is_some_and(|flags| flags & SKINNABLE != 0)
        || !wow_infra::world_knowledge::is_normal_skinning_entry(corpse.entry)
        || !state.professions.known
        || skill <= 0
        || skill < required_skill
        || from.map != to.map
        || !has_observed_tool_category(snapshot, SKINNING_TOOL_CATEGORY)
        || !safe_to_gather(snapshot)
    {
        return None;
    }
    let distance = wow_domain::distance::Yards::between(from.point, to.point)?.0;
    let spell = SKINNING_SPELLS
        .iter()
        .copied()
        .find(|spell| state.capabilities.spells.contains(spell))?;
    Some((spell, distance))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{Vec3, WorldPosition};
    use wow_state::{AuthoritativeState, entities::EntityState};

    #[test]
    fn skinnable_flag_does_not_infer_skill_tool_or_normal_corpse_kind() {
        let mut state = AuthoritativeState::default();
        let player = EntityId(1);
        let target = EntityId(2);
        let at = WorldPosition {
            map: 0,
            point: Vec3::new(1., 1., 1.),
            orientation: 0.,
        };
        state.session.in_world = true;
        state.session.character_guid = Some(player.0);
        state.position.player = Some(at);
        state.entities.0.insert(
            player,
            EntityState {
                id: player,
                kind: EntityKind::Player,
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        state.entities.0.insert(
            target,
            EntityState {
                id: target,
                kind: EntityKind::Unit,
                entry: 1125,
                health: Some((0, 10)),
                level: Some(19),
                unit_flags: Some(0x0400_0000),
                position: Some(at),
                ..Default::default()
            },
        );
        state.professions.known = true;
        state.professions.skills.insert(SKINNING_SKILL, (89, 150));
        state.capabilities.spells.insert(8613);
        state.inventory.equipment_slots_authoritative = true;
        state.inventory.equipped_items.insert(15, SKINNING_KNIFE);
        let choose =
            |state: &AuthoritativeState| ready_skinning_spell(&Snapshot::from_state(state), target);
        assert!(choose(&state).is_none(), "19 needs 90 below 100 skill");
        state.professions.skills.insert(SKINNING_SKILL, (90, 150));
        assert_eq!(choose(&state), Some((8613, 0.)));
        state.inventory.equipment_slots_authoritative = false;
        assert!(choose(&state).is_none());
        state.inventory.equipment_slots_authoritative = true;
        state.entities.0.get_mut(&target).unwrap().entry = 17156;
        assert!(
            choose(&state).is_none(),
            "a stock mining corpse is not normal Skinning"
        );
        state.entities.0.get_mut(&target).unwrap().entry = 1125;
        state.entities.0.get_mut(&target).unwrap().unit_flags = Some(0);
        assert!(choose(&state).is_none(), "corpse loot not proven completed");
    }
}
