# WotLK direct craft catalog
`crates/wow-policy/data/craft-recipes.rs` is a compact build-time catalog from
client build 12340 DBC plus the stock AzerothCore `data/sql/base/db_world`
tables. Rebuild locally (no game session or database connection):

```sh
python3 tools/generate_craft_recipes.py /path/to/data/dbc \
  /path/to/azerothcore/data/sql/base/db_world crates/wow-policy/data/craft-recipes.rs
python3 -m unittest discover -s tools/tests -p test_generate_craft_recipes.py
cargo test --locked --offline -p wow-policy gathering::crafting
```

The supported subset is a single ordinary self-targeted `CREATE_ITEM` effect
with unambiguous stock profession membership, a positive skill floor, a known
output, complete reagent pairs, and verified tool/focus definitions. Explicit
item targets, extra effects, SQL spell overrides, scripted spells, and unknown
requirements are not admitted. Tool categories use the same type and
superset-mask comparison as AzerothCore, and include item template skill
requirements. Focus ranges come from public, positive-range
`GAMEOBJECT_TYPE_SPELL_FOCUS` templates, never guessed names or locations.

`min_skill` is the `SkillLineAbility` minimum with a minimum learned rank of
one; it is not the rank to buy the recipe from a trainer. The consumer still
needs a currently known spell and authoritative profession, reagents, tools,
and any required live focus object. `output_min=1` is a conservative
confirmation floor, not the recipe's expected yield; neither a spell result
nor bonus/perfect output is synthesized. Actual inventory remains authoritative.
Enchanting here means direct item production (e.g. Runed Copper Rod), not
applying enchantments or disenchanting. Milling, prospecting, and research/
discovery are not direct recipes.
