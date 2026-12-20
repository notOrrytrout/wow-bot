//! Explicit stock permanent gear enchants, not trade enchants, scrolls or temporary imbues.
use crate::gathering::{crafting::tool_category_skill, resource};
use wow_domain::EntityId;
use wow_state::{Snapshot, inventory::InventoryState};

const ENCHANTING: u32 = 333;

#[derive(Debug)]
pub struct EnchantRecipe {
    pub spell: u32,
    pub enchant: u32,
    min_skill: u16,
    rod: u32,
    item_class: u32,
    subclasses: u32,
    inventory_types: u32,
    reagents: &'static [(u32, u32)],
}

// Reviewed stock rows: Spell.dbc effect 53 only, explicit item target 0x10,
// no focus, power-free casting and no scroll targets or triggered effects.
// Profession line is from SkillLineAbility.dbc; trainer_spell.sql supplies
// the stricter trainer rank where present. Rod categories are stock DBC.
const fn recipe(
    spell: u32,
    enchant: u32,
    min_skill: u16,
    rod: u32,
    (item_class, subclasses, inventory_types): (u32, u32, u32),
    reagents: &'static [(u32, u32)],
) -> EnchantRecipe {
    EnchantRecipe {
        spell,
        enchant,
        min_skill,
        rod,
        item_class,
        subclasses,
        inventory_types,
        reagents,
    }
}
const BRACER: (u32, u32, u32) = (4, 31, 1 << 9);
const CHEST: (u32, u32, u32) = (4, 31, (1 << 5) | (1 << 20));
const CLOAK: (u32, u32, u32) = (4, 31, 1 << 16);
const STOCK: &[EnchantRecipe] = &[
    recipe(7418, 41, 1, 6, BRACER, &[(10940, 1)]),
    recipe(7420, 41, 15, 6, CHEST, &[(10940, 1)]),
    recipe(7426, 44, 40, 6, CHEST, &[(10940, 2), (10938, 1)]),
    recipe(7454, 65, 45, 6, CLOAK, &[(10940, 1), (10938, 2)]),
    recipe(7457, 66, 50, 6, BRACER, &[(10940, 3)]),
    recipe(7748, 242, 60, 6, CHEST, &[(10940, 2), (10938, 2)]),
    recipe(7771, 783, 70, 6, CLOAK, &[(10940, 3), (10939, 1)]),
    recipe(
        7788,
        250,
        90,
        6,
        (2, 189939, 0),
        &[(10940, 2), (10939, 1), (10978, 1)],
    ),
    recipe(13378, 66, 105, 6, (4, 64, 0), &[(10998, 1), (10940, 2)]),
    recipe(13501, 724, 130, 7, BRACER, &[(11083, 2)]),
];

pub fn reviewed_enchant(spell: u32) -> Option<&'static EnchantRecipe> {
    STOCK
        .binary_search_by_key(&spell, |recipe| recipe.spell)
        .ok()
        .map(|i| &STOCK[i])
}

pub fn owned_enchant_target(inventory: &InventoryState, guid: EntityId) -> Option<u32> {
    if guid.0 == 0 {
        return None;
    }
    inventory
        .equipped_item_instances
        .values()
        .find(|item| inventory.equipment_slots_authoritative && item.guid == guid)
        .map(|item| item.item)
        .or_else(|| {
            let item = inventory.instances.get(&guid)?;
            (inventory.instances_authoritative
                && (23..39).contains(&item.backpack_slot)
                && item.count == 1
                && item.guid == guid)
                .then_some(item.item)
        })
}

pub fn ready(
    snapshot: &Snapshot,
    spell: u32,
    guid: EntityId,
    expected_current: u32,
) -> Result<&'static EnchantRecipe, &'static str> {
    let recipe = reviewed_enchant(spell).ok_or("enchant_recipe_unverified")?;
    let state = &snapshot.state;
    if !resource::safe_to_gather(snapshot)
        || !state.position.player.is_some_and(|p| p.point.is_finite())
    {
        return Err("enchant_player_not_ready");
    }
    if !state.capabilities.spells.contains(&spell)
        || !state.professions.known
        || state.professions.skill(ENCHANTING) < recipe.min_skill
    {
        return Err("enchant_spell_or_skill_missing");
    }
    if state
        .capabilities
        .spell_cooldowns
        .get(&spell)
        .is_some_and(|until| *until > wow_domain::time::Millis::wall_clock_now().0)
    {
        return Err("enchant_cooldown_active");
    }
    let inventory = &state.inventory;
    if !inventory.instances_authoritative || inventory.trade.open {
        return Err("enchant_inventory_unconfirmed");
    }
    let item = owned_enchant_target(inventory, guid).ok_or("enchant_item_unowned_or_unobserved")?;
    if inventory.owned_item_permanent_enchants.get(&guid) != Some(&expected_current) {
        return Err("enchant_original_slot_unconfirmed_or_changed");
    }
    if recipe.enchant == expected_current {
        return Err("enchant_effect_already_present");
    }
    let metadata = inventory
        .item_metadata
        .get(&item)
        .ok_or("enchant_item_template_unobserved")?;
    let accepts =
        |mask: u32, value| mask == 0 || 1_u32.checked_shl(value).is_some_and(|bit| mask & bit != 0);
    // Whitelisted weapon/armor masks exclude vellums, consumables, and trade.
    if metadata.item_class != recipe.item_class
        || !accepts(recipe.subclasses, metadata.subclass)
        || !accepts(recipe.inventory_types, metadata.inventory_type)
    {
        return Err("enchant_item_inapplicable");
    }
    if recipe.reagents.iter().any(|&(item, count)| {
        inventory
            .instances
            .values()
            .filter(|stack| stack.item == item && (23..39).contains(&stack.backpack_slot))
            .fold(0_u32, |total, stack| total.saturating_add(stack.count))
            < count
    }) {
        return Err("enchant_reagents_missing");
    }
    if !resource::has_observed_tool_where(snapshot, |item| {
        tool_category_skill(item, recipe.rod)
            .is_some_and(|(skill, rank)| rank == 0 || state.professions.skill(skill) >= rank)
    }) {
        return Err("enchant_rod_missing");
    }
    Ok(recipe)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_domain::{Vec3, WorldPosition};
    use wow_state::{
        AuthoritativeState,
        entities::EntityState,
        inventory::{InventoryItemInstance, ItemTemplateMetadata},
    };

    #[test]
    fn permanent_enchant_requires_exact_owned_target_and_stock_requirements() {
        let mut state = AuthoritativeState::default();
        let guid = EntityId(25);
        state.session.in_world = true;
        state.session.character_guid = Some(1);
        state.position.player = Some(WorldPosition {
            map: 0,
            point: Vec3::new(1., 2., 3.),
            orientation: 0.,
        });
        state.entities.0.insert(
            EntityId(1),
            EntityState {
                id: EntityId(1),
                health: Some((100, 100)),
                unit_flags: Some(0),
                mount_display_id: Some(0),
                shapeshift_form: Some(0),
                ..Default::default()
            },
        );
        state.capabilities.spells.insert(7420);
        state.professions.known = true;
        state.professions.skills.insert(ENCHANTING, (15, 75));
        state.inventory.instances_authoritative = true;
        state.inventory.item_metadata.insert(
            123,
            ItemTemplateMetadata {
                item_class: 4,
                subclass: 1,
                inventory_type: 5,
                ..Default::default()
            },
        );
        for (guid, item, slot) in [
            (guid, 123, 23),
            (EntityId(26), 10940, 24),
            (EntityId(27), 6218, 25),
        ] {
            state.inventory.instances.insert(
                guid,
                InventoryItemInstance {
                    guid,
                    item,
                    backpack_slot: slot,
                    count: 1,
                },
            );
        }
        let allow = |state: &AuthoritativeState, old| {
            ready(&Snapshot::from_state(state), 7420, guid, old).map(|r| r.enchant)
        };
        assert_eq!(
            allow(&state, 0),
            Err("enchant_original_slot_unconfirmed_or_changed")
        );
        state
            .inventory
            .owned_item_permanent_enchants
            .insert(guid, 0);
        assert_eq!(allow(&state, 0), Ok(41));
        assert_eq!(
            allow(&state, 99),
            Err("enchant_original_slot_unconfirmed_or_changed")
        );
        state
            .inventory
            .owned_item_permanent_enchants
            .insert(guid, 41);
        assert_eq!(allow(&state, 41), Err("enchant_effect_already_present"));
        state
            .inventory
            .owned_item_permanent_enchants
            .insert(guid, 99);
        assert_eq!(allow(&state, 99), Ok(41));
        state
            .inventory
            .item_metadata
            .get_mut(&123)
            .unwrap()
            .inventory_type = 16;
        assert_eq!(allow(&state, 99), Err("enchant_item_inapplicable"));
        state
            .inventory
            .item_metadata
            .get_mut(&123)
            .unwrap()
            .inventory_type = 5;
        state.professions.skills.insert(ENCHANTING, (14, 75));
        assert_eq!(allow(&state, 99), Err("enchant_spell_or_skill_missing"));
        state.professions.skills.insert(ENCHANTING, (15, 75));
        state.inventory.instances.remove(&EntityId(27));
        assert_eq!(allow(&state, 99), Err("enchant_rod_missing"));
        state.inventory.instances.remove(&EntityId(26));
        assert_eq!(allow(&state, 99), Err("enchant_reagents_missing"));
        state
            .inventory
            .instances
            .get_mut(&guid)
            .unwrap()
            .backpack_slot = 39;
        assert_eq!(allow(&state, 99), Err("enchant_item_unowned_or_unobserved"));
    }
}
