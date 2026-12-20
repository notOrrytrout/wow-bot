use wow_state::Snapshot;

#[derive(Clone, Debug)]
pub struct RecipeRequirement {
    pub recipe: u32,
    pub skill: Option<(u32, u16)>,
    pub reagents: Vec<(u32, u32)>,
}

pub fn can_craft(state: &Snapshot, req: &RecipeRequirement) -> bool {
    if !state.state.professions.known {
        return false;
    }
    if !state.state.professions.known_recipes.contains(&req.recipe) {
        return false;
    }
    if let Some((skill, required)) = req.skill
        && state.state.professions.skill(skill) < required
    {
        return false;
    }
    crate::economy::inventory::has_item_quantities(state, req.reagents.iter().copied())
}

/// An audited stock item-producing spell. This metadata is not evidence that a
/// character learned the recipe or is currently able to cast it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CraftRecipe {
    pub spell_id: u32,
    pub name: &'static str,
    pub skill_line: u32,
    pub min_skill: u16,
    pub output_item: u32,
    /// Conservative positive inventory quantity to observe, not a predicted yield.
    pub output_min: u32,
    pub reagents: &'static [(u32, u32)],
    pub tool_items: &'static [u32],
    pub tool_categories: &'static [u32],
    /// SpellFocusObject.dbc ID (0 means no required focus).
    pub spell_focus: u32,
}

const fn recipe(
    spell_id: u32,
    name: &'static str,
    (skill_line, min_skill): (u32, u16),
    output_item: u32,
    reagents: &'static [(u32, u32)],
    (tool_items, tool_categories, spell_focus): (&'static [u32], &'static [u32], u32),
) -> CraftRecipe {
    CraftRecipe {
        spell_id,
        name,
        skill_line,
        min_skill,
        output_item,
        output_min: 1,
        reagents,
        tool_items,
        tool_categories,
        spell_focus,
    }
}

include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/data/craft-recipes.rs"
));

pub fn craft_recipes() -> &'static [CraftRecipe] {
    CRAFT_RECIPES
}

pub fn craft_recipe(spell_id: u32) -> Option<&'static CraftRecipe> {
    CRAFT_RECIPES
        .binary_search_by_key(&spell_id, |recipe| recipe.spell_id)
        .ok()
        .map(|index| &CRAFT_RECIPES[index])
}

/// Returns the stock skill and rank needed to use an owned item for the given
/// tool category. A compatible tool with no skill requirement yields (0, 0).
pub fn tool_category_skill(item_entry: u32, required_category: u32) -> Option<(u32, u16)> {
    CRAFT_TOOLS
        .binary_search_by_key(&(item_entry, required_category), |row| (row.0, row.1))
        .ok()
        .map(|index| (CRAFT_TOOLS[index].2, CRAFT_TOOLS[index].3))
}

/// Stock search range for a matching positive-range spell-focus template.
/// The caller must still verify a live nearby instance, map and floor.
pub fn spell_focus_range(entry_id: u32, required_focus_id: u32) -> Option<f32> {
    CRAFT_FOCUSES
        .binary_search_by_key(&(entry_id, required_focus_id), |row| (row.0, row.1))
        .ok()
        .map(|index| CRAFT_FOCUSES[index].2 as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wow_state::{AuthoritativeState, Snapshot};

    #[test]
    fn stock_catalog_covers_all_ten_direct_producing_professions() {
        for (spell, skill, output) in [
            (2330, 171, 118),    // Alchemy
            (2663, 164, 2853),   // Blacksmithing
            (2149, 165, 2302),   // Leatherworking
            (2963, 197, 2996),   // Tailoring
            (3918, 202, 4357),   // Engineering
            (25255, 755, 20816), // Jewelcrafting
            (45382, 773, 1180),  // Inscription
            (2538, 185, 2679),   // Cooking
            (3275, 129, 1251),   // First Aid
            (7421, 333, 6218),   // Enchanting (direct rod craft)
        ] {
            let recipe = craft_recipe(spell).unwrap();
            assert_eq!((recipe.skill_line, recipe.output_item), (skill, output));
            assert!(recipe.min_skill > 0 && !recipe.reagents.is_empty());
            assert_eq!(recipe.output_min, 1);
        }
        assert!(
            craft_recipes()
                .windows(2)
                .all(|w| w[0].spell_id < w[1].spell_id)
        );

        for spell in [
            7428,  // Enchant Bracer - Minor Deflection (targets an item)
            13262, // Disenchant
            51005, // Milling
            31252, // Prospecting
            60893, // Northrend Alchemy Research
        ] {
            assert_eq!(craft_recipe(spell), None);
        }
    }

    #[test]
    fn preserves_reagents_and_distinct_tool_and_focus_requirements() {
        let potion = craft_recipe(2330).unwrap();
        assert_eq!(potion.reagents, &[(2447, 1), (765, 1), (3371, 1)]);

        let anvil_craft = craft_recipe(2663).unwrap();
        assert_eq!(anvil_craft.spell_focus, 1);
        assert_eq!(anvil_craft.tool_categories, &[162]);
        assert_eq!(tool_category_skill(5956, 162), Some((0, 0)));
        assert_eq!(tool_category_skill(5956, 121), None);
        assert_eq!(spell_focus_range(1684, 1), Some(10.0));
        assert_eq!(spell_focus_range(1684, 4), None);
        assert_eq!(spell_focus_range(186972, 4), Some(10.0));

        let scroll = craft_recipe(45382).unwrap();
        assert_eq!(scroll.tool_categories, &[121]);
        assert_eq!(tool_category_skill(39505, 121), Some((773, 1)));
        assert_eq!(craft_recipe(25278).unwrap().tool_items, &[20815]);
    }

    #[test]
    fn crafting_requires_known_recipe_sufficient_rank_and_all_materials() {
        let mut state = Snapshot::from_state(&AuthoritativeState::default());
        let req = RecipeRequirement {
            recipe: 44,
            skill: Some((164, 20)),
            reagents: vec![(100, 2)],
        };
        assert!(!can_craft(&state, &req));
        state.state.professions.known = true;
        state.state.professions.known_recipes.insert(44);
        state.state.professions.skills.insert(164, (19, 75));
        state.state.inventory.items.insert(100, 2);
        assert!(!can_craft(&state, &req));
        state.state.professions.skills.insert(164, (20, 75));
        assert!(can_craft(&state, &req));
        state.state.inventory.items.insert(100, 1);
        assert!(!can_craft(&state, &req));
    }
}
