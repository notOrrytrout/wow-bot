use super::*;
use std::io::{BufRead, BufReader};

const SKILLS: [u32; 10] = [129, 164, 165, 171, 185, 197, 202, 333, 755, 773];

fn sql_rows<const N: usize>(
    path: &Path,
    columns: [&str; N],
    mut accept: impl FnMut([i64; N]) -> Result<()>,
) -> Result<()> {
    let mut creating = false;
    let mut fields = Vec::new();
    for line in BufReader::new(fs::File::open(path)?).lines() {
        let line = line?;
        let line = line.trim_start();
        if !creating {
            creating = line.starts_with("CREATE TABLE");
        } else if let Some(field) = line.strip_prefix('`').and_then(|line| line.split_once('`')) {
            fields.push(field.0.to_owned());
        } else if line.starts_with(')') {
            break;
        }
    }
    let positions = columns.map(|col| fields.iter().position(|field| field == col));
    ensure!(
        positions.iter().all(Option::is_some),
        "{} missing required CREATE TABLE columns {:?}",
        path.display(),
        columns
    );
    let named: Vec<_> = fields.iter().map(|field| Some(field.as_str())).collect();
    crate::sql_dump::for_each_row(
        path,
        path.file_stem().and_then(OsStr::to_str),
        Some(&named),
        |row| {
            ensure!(
                row.len() == fields.len(),
                "{} had a row with the wrong width",
                path.display()
            );
            let mut output = [0; N];
            for (i, position) in positions.iter().enumerate() {
                let value = row[position.expect("checked")]
                    .as_deref()
                    .context("expected SQL integer, got NULL")?;
                output[i] = value
                    .parse()
                    .with_context(|| format!("expected SQL integer in {}", columns[i]))?;
            }
            accept(output)
        },
    )
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Parts {
    output: u32,
    // Preserve the first reagent slot order while coalescing repeated slots.
    reagents: Vec<(u32, u32)>,
    tools: BTreeSet<u32>,
    categories: BTreeSet<u32>,
    focus: u32,
}

fn recipe_parts(
    row: &[u32],
    known_items: impl Fn(u32) -> bool,
    allowed_categories: &BTreeSet<u32>,
    allowed_focuses: &BTreeSet<u32>,
) -> Option<Parts> {
    let any = |range: std::ops::Range<usize>| row[range].iter().any(|&n| n != 0);
    if row[71..74] != [24, 0, 0]
        || row[86..92] != [1, 0, 0, 0, 0, 0]
        || any(12..18)
        || any(19..28)
        || any(42..46)
        || row[204] != 0
        || row[226] != 0
        || row[68..71] != [u32::MAX, 0, 0]
        || any(116..119)
        || row[224] != 0
    {
        return None;
    }
    let focus = row[18];
    let tools: BTreeSet<_> = row[50..52].iter().copied().filter(|&n| n != 0).collect();
    let categories: BTreeSet<_> = row[222..224].iter().copied().filter(|&n| n != 0).collect();
    let output = row[107];
    if !known_items(output)
        || tools.iter().any(|&id| !known_items(id))
        || !categories.is_subset(allowed_categories)
        || (focus != 0 && !allowed_focuses.contains(&focus))
    {
        return None;
    }
    let mut reagents: Vec<(u32, u32)> = Vec::new();
    for (&item, &quantity) in row[52..60].iter().zip(&row[60..68]) {
        if (item == 0) != (quantity == 0)
            || (item != 0 && !known_items(item))
            || (item != 0 && item == output)
        {
            return None;
        }
        if item != 0 {
            if let Some(r) = reagents.iter_mut().find(|r| r.0 == item) {
                r.1 = r.1.checked_add(quantity)?;
            } else {
                reagents.push((item, quantity));
            }
        }
    }
    (!reagents.is_empty()).then_some(Parts {
        output,
        reagents,
        tools,
        categories,
        focus,
    })
}

fn ids(dbc: &Path, name: &str, fields: usize) -> Result<BTreeSet<u32>> {
    Ok(exact_dbc(&dbc.join(name), fields)?
        .integer_rows(Some(1))?
        .map(|row| row[0])
        .collect())
}

pub(super) fn generate(dbc: &Path, world: &Path) -> Result<String> {
    let spell = exact_dbc(&dbc.join("Spell.dbc"), SPELL_FIELDS)?;
    let skills = ids(dbc, "SkillLine.dbc", 56)?;
    let client_items = ids(dbc, "Item.dbc", 8)?;
    let categories: BTreeMap<_, _> = exact_dbc(&dbc.join("TotemCategory.dbc"), 20)?
        .integer_rows(None)?
        .map(|r| (r[0], (r[18], r[19])))
        .collect();
    let focus_ids = ids(dbc, "SpellFocusObject.dbc", 18)?;
    let mut items = BTreeMap::new();
    sql_rows(
        &world.join("item_template.sql"),
        [
            "entry",
            "TotemCategory",
            "RequiredSkill",
            "RequiredSkillRank",
        ],
        |[entry, category, skill, rank]| {
            if let Ok(entry) = u32::try_from(entry)
                && client_items.contains(&entry)
            {
                items.insert(entry, (category, skill, rank));
            }
            Ok(())
        },
    )?;
    let mut focuses = Vec::new();
    sql_rows(
        &world.join("gameobject_template.sql"),
        ["entry", "type", "Data0", "Data1", "Data3", "Data4"],
        |[entry, kind, focus, dist, server_only, quest]| {
            if kind == 8
                && let Ok(focus) = u32::try_from(focus)
                && focus_ids.contains(&focus)
                && dist > 0
                && server_only == 0
                && quest == 0
            {
                focuses.push((entry, focus, dist));
            }
            Ok(())
        },
    )?;
    let mut excluded = BTreeSet::new();
    sql_rows(
        &world.join("spell_script_names.sql"),
        ["spell_id"],
        |[id]| {
            excluded.insert(i128::from(id).abs());
            Ok(())
        },
    )?;
    sql_rows(&world.join("spell_dbc.sql"), ["ID"], |[id]| {
        excluded.insert(i128::from(id));
        Ok(())
    })?;
    let valid_categories: BTreeSet<_> = items
        .values()
        .filter_map(|&(category, skill, rank)| {
            let category = u32::try_from(category).ok()?;
            let skill = u32::try_from(skill).ok()?;
            (categories.contains_key(&category)
                && (skill == 0 || skills.contains(&skill))
                && (0..=65535).contains(&rank))
            .then_some(category)
        })
        .collect();
    let category_matches = |available: u32, &(kind, mask): &(u32, u32)| {
        let (have_kind, have_mask) = categories[&available];
        have_kind == kind && (have_mask & mask) == mask
    };
    let category_requirements: BTreeSet<_> = categories
        .iter()
        .filter(|(_, req)| {
            valid_categories
                .iter()
                .any(|&available| category_matches(available, req))
        })
        .map(|(&id, _)| id)
        .collect();
    let available_focuses: BTreeSet<_> = focuses.iter().map(|&(_, focus, _)| focus).collect();
    let mut abilities: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
    for row in exact_dbc(&dbc.join("SkillLineAbility.dbc"), 14)?.integer_rows(None)? {
        let (skill, id, rank) = (row[1], row[2], row[7]);
        if SKILLS.contains(&skill) && skills.contains(&skill) && rank <= 65535 {
            abilities
                .entry(id)
                .or_default()
                .insert((skill, rank.max(1)));
        }
    }
    let mut recipes = Vec::new();
    for row in spell.integer_rows(None)? {
        let id = row[0];
        let Some(skills) = abilities.get(&id).filter(|s| s.len() == 1) else {
            continue;
        };
        if excluded.contains(&i128::from(id)) {
            continue;
        }
        if let Some(parts) = recipe_parts(
            &row,
            |item| items.contains_key(&item),
            &category_requirements,
            &available_focuses,
        ) {
            let name = dbc_string(spell.strings(), row[136]);
            if !name.is_empty() {
                recipes.push((id, name, *skills.first().expect("checked"), parts));
            }
        }
    }
    let discovered: BTreeSet<_> = recipes.iter().map(|(_, _, (skill, _), _)| *skill).collect();
    ensure!(
        discovered.into_iter().eq(SKILLS),
        "not all ten stock craft skills have verified recipes"
    );
    let required: BTreeSet<_> = recipes
        .iter()
        .flat_map(|(_, _, _, p)| p.categories.iter().copied())
        .chain([165, 166])
        .collect();
    let used_focus: BTreeSet<_> = recipes.iter().map(|(_, _, _, p)| p.focus).collect();
    let mut result = String::from(
        "// @generated by tools/generate_craft_recipes.py from stock WotLK build 12340\n// DBC and AzerothCore db_world base SQL. Do not hand-edit.\n#[rustfmt::skip]\nstatic CRAFT_RECIPES: &[CraftRecipe] = &[\n",
    );
    recipes.sort();
    for (id, name, (skill, rank), parts) in recipes {
        let tools: Vec<_> = parts.tools.into_iter().collect();
        let categories: Vec<_> = parts.categories.into_iter().collect();
        writeln!(
            result,
            "    recipe({id}, {name:?}, ({skill}, {rank}), {}, &{:?}, (&{tools:?}, &{categories:?}, {})),",
            parts.output, parts.reagents, parts.focus
        )?;
    }
    result.push_str("];\n\n#[rustfmt::skip]\nstatic CRAFT_TOOLS: &[(u32, u32, u32, u16)] = &[\n");
    for (entry, (category, skill, rank)) in items {
        let Ok(category) = u32::try_from(category) else {
            continue;
        };
        if !valid_categories.contains(&category) {
            continue;
        }
        for required in &required {
            let req = categories
                .get(required)
                .with_context(|| format!("missing required totem category {required}"))?;
            if category_matches(category, req) {
                writeln!(result, "    ({entry}, {required}, {skill}, {rank}),")?;
            }
        }
    }
    result.push_str("];\n\n#[rustfmt::skip]\nstatic CRAFT_FOCUSES: &[(u32, u32, u32)] = &[\n");
    focuses.sort_unstable();
    for (entry, focus, dist) in focuses {
        if used_focus.contains(&focus) {
            writeln!(result, "    ({entry}, {focus}, {dist}),")?;
        }
    }
    result.push_str("];\n");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_recipe_checks_effect_targets_and_merges_reagent_slots() {
        let mut row = vec![0; SPELL_FIELDS];
        for (i, value) in [
            (68, u32::MAX),
            (71, 24),
            (86, 1),
            (52, 10),
            (60, 2),
            (53, 10),
            (61, 2),
            (107, 20),
            (50, 30),
            (222, 42),
            (18, 3),
        ] {
            row[i] = value;
        }
        let known = |item| [10, 20, 30].contains(&item);
        let parse =
            |row: &[u32]| recipe_parts(row, known, &BTreeSet::from([42]), &BTreeSet::from([3]));
        assert_eq!(
            parse(&row).unwrap(),
            Parts {
                output: 20,
                reagents: vec![(10, 4)],
                tools: BTreeSet::from([30]),
                categories: BTreeSet::from([42]),
                focus: 3
            }
        );
        for (i, bad) in [
            (72, 90),
            (71, 99),
            (71, 157),
            (86, 6),
            (16, 16),
            (107, 99),
            (107, 10),
            (52, 99),
            (60, 0),
            (50, 999),
            (222, 999),
            (18, 999),
            (116, 999),
            (60, u32::MAX),
        ] {
            let previous = std::mem::replace(&mut row[i], bad);
            assert!(parse(&row).is_none(), "field {i}, value {bad}");
            row[i] = previous;
        }
    }
}
