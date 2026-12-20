use super::crafting::{CraftRecipe, craft_recipe, spell_focus_range, tool_category_skill};
use wow_state::{Snapshot, entities::EntityKind};

/// A recipe, its requirements and its output come only from the shared catalog.
pub fn ready(snapshot: &Snapshot, spell: u32) -> Result<&'static CraftRecipe, &'static str> {
    let recipe = craft_recipe(spell).ok_or("craft_recipe_unverified")?;
    let state = &snapshot.state;
    let at = state
        .position
        .player
        .filter(|p| p.point.is_finite())
        .ok_or("craft_player_unobserved")?;
    if !super::resource::safe_to_gather(snapshot) {
        return Err("craft_player_not_ready");
    }
    if !state.capabilities.spells.contains(&spell)
        || !state.professions.known
        || state.professions.skill(recipe.skill_line) < recipe.min_skill.max(1)
    {
        return Err("craft_spell_or_skill_missing");
    }
    if state
        .capabilities
        .spell_cooldowns
        .get(&spell)
        .is_some_and(|until| *until > wow_domain::time::Millis::wall_clock_now().0)
    {
        return Err("craft_spell_on_cooldown");
    }
    let inventory = &state.inventory;
    if !inventory.instances_authoritative
        || inventory.trade.open
        || inventory.current_loot.is_some()
    {
        return Err("craft_inventory_unconfirmed");
    }
    let backpack_count = |item| {
        inventory
            .instances
            .values()
            .filter(|stack| stack.item == item)
            .fold(0u32, |count, stack| count.saturating_add(stack.count))
    };
    if recipe
        .reagents
        .iter()
        .any(|&(item, count)| backpack_count(item) < count)
    {
        return Err("craft_reagents_missing");
    }
    if !recipe
        .tool_items
        .iter()
        .copied()
        .all(|item| super::resource::has_observed_tool(snapshot, item))
        || !recipe.tool_categories.iter().all(|&category| {
            super::resource::has_observed_tool_where(snapshot, |item| {
                tool_category_skill(item, category).is_some_and(|(skill, rank)| {
                    rank == 0 || state.professions.skill(skill) >= rank
                })
            })
        })
    {
        return Err("craft_tool_missing");
    }
    if recipe.spell_focus != 0
        && !state.entities.0.values().any(|focus| {
            focus.kind == EntityKind::GameObject
                && focus.interactable
                && focus.id.0 != 0
                && spell_focus_range(focus.entry, recipe.spell_focus).is_some_and(|range| {
                    focus.position.is_some_and(|p| {
                        p.map == at.map
                            && p.point.is_finite()
                            && (p.point.z - at.point.z).abs() <= 2.
                            && p.point.distance(at.point) <= range.min(5.0)
                    })
                })
        })
    {
        return Err("craft_focus_not_observed");
    }
    Ok(recipe)
}
