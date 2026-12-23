#!/usr/bin/env python3
"""Build a compact, conservative ground-effect spell classification from WotLK DBC.

AzerothCore DynamicObject does not carry positivity. Use only exact persistent
area aura slots and known harmful aura / enemy-area selector combinations
(SharedDefines.h, SpellAuraDefines.h, and DynObjAura::FillTargetMap).
Unclassified spells remain unknown; custom scripts and overrides are not guessed.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path

from generate_spell_catalog import FIELDS, SPELL_FIELDS, indexed_rows

PERSISTENT_AREA_AURA = 27
APPLY_AURA = 6
SCHOOL_DAMAGE = 2
PERIODIC_TRIGGER_SPELL = 23
HARMFUL_AURAS = {
    3,  # SPELL_AURA_PERIODIC_DAMAGE
    5,  # SPELL_AURA_MOD_CONFUSE
    6,  # SPELL_AURA_MOD_CHARM
    7,  # SPELL_AURA_MOD_FEAR
    12, # SPELL_AURA_MOD_STUN
    25, # SPELL_AURA_MOD_PACIFY
    26, # SPELL_AURA_MOD_ROOT
    27, # SPELL_AURA_MOD_SILENCE
    33, # SPELL_AURA_MOD_DECREASE_SPEED
    53, # SPELL_AURA_PERIODIC_LEECH
    89, # SPELL_AURA_PERIODIC_DAMAGE_PERCENT
}
TARGET_UNIT_CASTER = 1
ENEMY_AREA = {16, 28}  # TARGET_UNIT_DEST_AREA_ENEMY, TARGET_DEST_DYNOBJ_ENEMY
ALLY_AREA = {29, 31}   # TARGET_DEST_DYNOBJ_ALLY, TARGET_UNIT_DEST_AREA_ALLY
TARGET_DEST_CHANNEL_TARGET = 76
TARGET_A_START = 86
TARGET_B_START = 89
TRIGGER_START = 116


def slots(row):
    """(effect, aura, target A, target B, trigger spell), one tuple per slot."""
    return [
        (row[FIELDS["effect_start"] + i], row[FIELDS["effect_aura_start"] + i],
         row[TARGET_A_START + i], row[TARGET_B_START + i], row[TRIGGER_START + i])
        for i in range(3)
    ]


def enemy_area(a, b):
    # B's explicit ally selector wins in DynObjAura::FillTargetMap.
    return b in ENEMY_AREA or (not b and a in ENEMY_AREA)


def channel_damages_ground_target(row):
    """Known damaging channel tick aimed at the original channel destination.

    Blizzard, Rain of Fire and Volley use an enemy-targeted persistent dummy
    aura plus a caster periodic trigger whose school-damage spell explicitly
    selects TARGET_DEST_CHANNEL_TARGET and TARGET_UNIT_DEST_AREA_ENEMY.
    Do not infer script-only/dummy/unknown trigger behavior.
    """
    return any(effect == SCHOOL_DAMAGE and a == TARGET_DEST_CHANNEL_TARGET and b in ENEMY_AREA
               for effect, _aura, a, b, _trigger in slots(row))


def classify(rows):
    harmful, ally_only = [], []
    for spell, row in sorted(rows.items()):
        all_slots = slots(row)
        area = [slot for slot in all_slots if slot[0] == PERSISTENT_AREA_AURA]
        if not area:
            continue
        if all(b in ALLY_AREA for _effect, _aura, _a, b, _trigger in area):
            ally_only.append(spell)
            continue
        enemy_area_slots = [slot for slot in area if enemy_area(slot[2], slot[3])]
        if not enemy_area_slots:
            continue
        if any(aura in HARMFUL_AURAS for _effect, aura, _a, _b, _trigger in enemy_area_slots):
            harmful.append(spell)
            continue
        # Directly linked periodic area trigger with exact damaging area
        # selector, or the stock channel-destination pattern above.
        if any(aura == PERIODIC_TRIGGER_SPELL and trigger in rows and
               any(effect == SCHOOL_DAMAGE and enemy_area(a, b)
                   for effect, _aura, a, b, _trigger in slots(rows[trigger]))
               for _effect, aura, _a, _b, trigger in enemy_area_slots):
            harmful.append(spell)
            continue
        if any(effect == APPLY_AURA and aura == PERIODIC_TRIGGER_SPELL
               and a == TARGET_UNIT_CASTER and b == 0 and trigger in rows
               and channel_damages_ground_target(rows[trigger])
               for effect, aura, a, b, trigger in all_slots):
            harmful.append(spell)
    return harmful, ally_only


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("spell_dbc", type=Path)
    parser.add_argument("--output", type=Path, default=Path(
        "crates/wow-policy/data/ground-effect-spells.json"))
    args = parser.parse_args()
    rows = indexed_rows(args.spell_dbc, SPELL_FIELDS)
    harmful, ally_only = classify(rows)
    manifest = {
        "schema_version": 1,
        "source": "Spell.dbc: explicit persistent area aura + reviewed harmful/ally selectors",
        "source_sha256": hashlib.sha256(args.spell_dbc.read_bytes()).hexdigest(),
        "harmful_spell_ids": harmful,
        "ally_only_spell_ids": ally_only,
    }
    args.output.write_text(json.dumps(manifest, indent=2) + "\n")
    print(f"wrote {len(harmful)} harmful and {len(ally_only)} ally-only ground-effect spells")


if __name__ == "__main__":
    main()
