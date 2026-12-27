#!/usr/bin/env python3
"""Extract only fixed permanent self school-damage auras from WotLK 12340 DBC.

The authoritative item query OnEquip trigger is checked separately at runtime.
Field layout and value semantics correspond to AzerothCore DBCStructure.h,
SpellEffectInfo::CalcValue and AuraEffect::HandleModDamageDone.
"""
from pathlib import Path
import argparse
import hashlib
import json
import struct
from dbc import read_wdbc

MAGIC_SCHOOLS = 0x7E


def signed(value):
    return struct.unpack("<i", struct.pack("<I", value))[0]


def fixed_damage_auras(row, permanent_durations):
    # No form/target/caster requirements, cooldown, proc or equipped weapon
    # restrictions. A real equip spell is still required to activate the row.
    if (row[40] not in permanent_durations or any(row[12:28])
            or any(row[29:35]) or row[36] or row[49]
            or signed(row[68]) != -1 or row[69] or row[70]):
        return []
    out = []
    for i in range(3):
        if not row[71+i]:
            continue
        # Only unconditional self auras. Healing modifiers can coexist but
        # are not school damage; don't infer a damage bonus from healing.
        if (row[71+i] != 6 or row[95+i] not in (13, 135)
                or row[86+i] != 1 or row[89+i] or row[92+i]
                or row[98+i] or row[104+i] or row[116+i]
                or row[77+i] or row[119+i] or row[74+i] not in (0,1)):
            return []
        if row[95+i] != 13:
            continue
        mask = row[110+i]
        amount = signed(row[80+i]) + row[74+i]
        # Keep only magic damage, reject unknown masks and nonpositive values.
        if not mask or mask & ~MAGIC_SCHOOLS or amount <= 0:
            return []
        out.append([mask, amount])
    return out


def generate(dbc_dir):
    spell = read_wdbc(dbc_dir / "Spell.dbc", minimum_fields=234)
    durations = read_wdbc(dbc_dir / "SpellDuration.dbc", minimum_fields=4)
    permanent = {r[0] for r in durations.iter_integer_rows(4)
                 if signed(r[1]) == -1 and r[2] == 0 and signed(r[3]) == -1}
    records = {}
    for row in spell.iter_integer_rows(234):
        if not row[0]:
            continue
        effects = fixed_damage_auras(row, permanent)
        if effects:
            if str(row[0]) in records:
                raise ValueError(f"duplicate spell ID {row[0]}")
            records[str(row[0])] = effects
    return {"format_version": 1, "client_build": 12340,
            "source_sha256": {"Spell.dbc": hashlib.sha256(spell.source).hexdigest(),
                               "SpellDuration.dbc": hashlib.sha256(durations.source).hexdigest()},
            "school_damage_auras": records}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dbc_dir", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    args.output.write_text(json.dumps(generate(args.dbc_dir), separators=(",", ":")) + "\n")


if __name__ == "__main__":
    main()
