#!/usr/bin/env python3
"""Build the reviewed 3.3.5a direct craft subset from local stock DBC and AzerothCore world SQL."""
from __future__ import annotations

import argparse
import json
from pathlib import Path

from dbc import read_wdbc
from generate_spell_catalog import SPELL_FIELDS, dbc_string
from sql_dump import insert_rows

# First Aid, Blacksmithing, Leatherworking, Alchemy, Cooking, Tailoring,
# Engineering, Enchanting, Jewelcrafting, Inscription.
SKILLS = {129, 164, 165, 171, 185, 197, 202, 333, 755, 773}
SPELL_EFFECT_CREATE_ITEM = 24
TARGET_UNIT_CASTER = 1


def dbc(path, fields):
    table = read_wdbc(path, require_exact_record_size=True)
    if table.field_count != fields:
        raise ValueError(f"{path.name} must have {fields} fields")
    return table


def sql_rows(path, columns):
    # Stock base dumps may use positional INSERTs; resolve via their CREATE TABLE.
    with path.open(encoding="utf-8") as stream:
        fields = []
        for line in stream:
            if line.startswith("CREATE TABLE"):
                break
        for line in stream:
            if line.lstrip().startswith("`"):
                fields.append(line.split("`")[1])
            elif line.startswith(")"):
                break
    indexes = [fields.index(name) for name in columns]
    for row in insert_rows(path, path.stem, columns=tuple(fields)):
        if len(row) != len(fields):
            raise ValueError(f"{path.name} had a row with the wrong width")
        yield [int(row[i]) for i in indexes]


def recipe_parts(row, available_items, allowed_categories, allowed_focuses):
    """Only one ordinary self-targeted CREATE_ITEM, never item targets or bonus effects."""
    if (
        row[71:74] != (SPELL_EFFECT_CREATE_ITEM, 0, 0)
        or row[86:92] != (TARGET_UNIT_CASTER, 0, 0, 0, 0, 0)
        or any(row[12:18])  # stances, explicit targets, creature type
        or any(row[19:28])  # facing and aura gates
        or any(row[42:46]) or row[204] or row[226]  # power/rune costs
        or row[68:71] != (0xFFFFFFFF, 0, 0)  # no equipped-item requirements
        or any(row[116:119]) or row[224]  # no trigger spell or area-group requirement
    ):
        return None
    focus = row[18]
    tools = tuple(sorted(set(row[50:52]) - {0}))
    categories = tuple(sorted(set(row[222:224]) - {0}))
    output = row[107]
    if (
        output not in available_items or any(item not in available_items for item in tools)
        or any(category not in allowed_categories for category in categories)
        or (focus and focus not in allowed_focuses)
    ):
        return None
    reagents = {}
    for item, quantity in zip(row[52:60], row[60:68]):
        if (item == 0) != (quantity == 0) or (item and item not in available_items):
            return None
        if item:
            reagents[item] = reagents.get(item, 0) + quantity
    # Avoid recipes with ambiguous inventory confirmation (output also consumed).
    if not reagents or output in reagents or any(q > 0xFFFFFFFF for q in reagents.values()):
        return None
    return output, reagents, tools, categories, focus


def generate(dbc_dir, world_dir):
    spell = dbc(dbc_dir / "Spell.dbc", SPELL_FIELDS)
    skills = {r[0] for r in dbc(dbc_dir / "SkillLine.dbc", 56).iter_integer_rows(1)}
    client_items = {r[0] for r in dbc(dbc_dir / "Item.dbc", 8).iter_integer_rows(1)}
    cat = {r[0]: r[18:20] for r in dbc(dbc_dir / "TotemCategory.dbc", 20).iter_integer_rows()}
    focus_ids = {r[0] for r in dbc(dbc_dir / "SpellFocusObject.dbc", 18).iter_integer_rows(1)}
    items = {
        entry: (category, skill, rank)
        for entry, category, skill, rank in sql_rows(
            world_dir / "item_template.sql", ("entry", "TotemCategory", "RequiredSkill", "RequiredSkillRank")
        ) if entry in client_items
    }
    focuses = [
        (entry, focus, dist)
        for entry, kind, focus, dist, server_only, quest_id in sql_rows(
            world_dir / "gameobject_template.sql", ("entry", "type", "Data0", "Data1", "Data3", "Data4")
        ) if kind == 8 and focus in focus_ids and dist > 0 and not server_only and not quest_id
    ]
    # Non-stock/server-overridden and explicit scripts are outside the direct craft subset.
    excluded = {
        abs(row[0]) for row in sql_rows(world_dir / "spell_script_names.sql", ("spell_id",))
    } | {row[0] for row in sql_rows(world_dir / "spell_dbc.sql", ("ID",))}
    valid_categories = {
        item_category for item_category, skill, rank in items.values()
        if item_category in cat and (not skill or skill in skills) and 0 <= rank <= 65535
    }
    category_requirements = {
        req for req, (req_type, req_mask) in cat.items()
        if any(cat[c][0] == req_type and (cat[c][1] & req_mask) == req_mask
               for c in valid_categories)
    }
    available_focuses = {focus for _, focus, _ in focuses}
    ability = {}
    for row in dbc(dbc_dir / "SkillLineAbility.dbc", 14).iter_integer_rows():
        skill, skill_spell, rank = row[1], row[2], row[7]
        if skill in SKILLS and skill in skills and 0 <= rank <= 65535:
            ability.setdefault(skill_spell, set()).add((skill, max(1, rank)))
    recipes = []
    for row in spell.iter_integer_rows():
        spell_id = row[0]
        if len(ability.get(spell_id, ())) != 1 or spell_id in excluded:
            continue
        parts = recipe_parts(row, items, category_requirements, available_focuses)
        name = dbc_string(spell.strings, row[136])
        if parts and name:
            recipes.append((spell_id, name, next(iter(ability[spell_id])), parts))
    if {skill for _, _, (skill, _), _ in recipes} != SKILLS:
        raise ValueError("not all ten stock craft skills have verified recipes")
    # Stock OpenLock/Skinning casts need these tool categories too.
    # Compile them with the same DBC category matching as recipe tools.
    categories_used = {c for _, _, _, p in recipes for c in p[3]} | {165, 166}
    focus_used = {p[4] for _, _, _, p in recipes}
    lines = [
        "// @generated by tools/generate_craft_recipes.py from stock WotLK build 12340",
        "// DBC and AzerothCore db_world base SQL. Do not hand-edit.",
        "#[rustfmt::skip]",
        "static CRAFT_RECIPES: &[CraftRecipe] = &[",
    ]
    for spell_id, name, (skill, rank), (out, reagent, tools, categories, focus) in sorted(recipes):
        name = json.dumps(name, ensure_ascii=False)
        lines.append(
            f"    recipe({spell_id}, {name}, ({skill}, {rank}), {out}, &{list(reagent.items())},"
            f" (&{list(tools)}, &{list(categories)}, {focus})),"
        )
    lines += ["];", "", "#[rustfmt::skip]", "static CRAFT_TOOLS: &[(u32, u32, u32, u16)] = &["]
    for entry, (category, skill, rank) in sorted(items.items()):
        if category not in valid_categories:
            continue
        category_type, category_mask = cat[category]
        for required in sorted(categories_used):
            req_type, req_mask = cat[required]
            if category_type == req_type and (category_mask & req_mask) == req_mask:
                lines.append(f"    ({entry}, {required}, {skill}, {rank}),")
    lines += ["];", "", "#[rustfmt::skip]", "static CRAFT_FOCUSES: &[(u32, u32, u32)] = &["]
    lines += [f"    ({entry}, {focus}, {dist})," for entry, focus, dist in sorted(focuses) if focus in focus_used]
    return "\n".join(lines + ["];", ""])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dbc_dir", type=Path)
    parser.add_argument("db_world_dir", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.write_text(generate(args.dbc_dir, args.db_world_dir), encoding="utf-8")
