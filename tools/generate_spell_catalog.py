#!/usr/bin/env python3
"""Generate shared player-class spell semantics from WotLK 3.3.5a DBC files."""
from __future__ import annotations

import argparse
import hashlib
import json
import re
import struct
from pathlib import Path
from dbc import read_wdbc

BUILD = 12340
CLASS_IDS = (1, 2, 3, 4, 5, 6, 7, 8, 9, 11)
ONLY_STEALTHED_ATTRIBUTE = 0x00020000
STEALTH_AURA_TYPE = 16
PET_LIFECYCLE_EFFECTS = {55, 56, 57, 101, 102, 109}
DIRECT_DAMAGE_EFFECTS = {1, 2, 7, 8, 9, 17, 31, 58, 62}
SPELL_EFFECT_APPLY_AURA = 6
SPELL_AURA_MOUNTED = 78
SPELL_AURA_PERIODIC_DAMAGE = 3
SPELL_AURA_PERIODIC_LEECH = 53

# WotLK Spell.dbc offsets are reviewed against AzerothCore DBCStructure.h.
FIELDS = {
    "id": 0,
    "attributes": 4,
    "attributes_ex": 5,
    "attributes_ex2": 6,
    "attributes_ex3": 7,
    "attributes_ex4": 8,
    "attributes_ex5": 9,
    "attributes_ex6": 10,
    "attributes_ex7": 11,
    "stance_mask": 12,
    "stance_exclude": 14,
    "targets": 16,
    "target_creature_type": 17,
    "spell_focus": 18,
    "facing_flags": 19,
    "caster_aura_state": 20,
    "target_aura_state": 21,
    "caster_aura_state_not": 22,
    "target_aura_state_not": 23,
    "caster_aura_spell": 24,
    "target_aura_spell": 25,
    "exclude_caster_aura_spell": 26,
    "exclude_target_aura_spell": 27,
    "cast_time_index": 28,
    "cooldown_ms": 29,
    "category_cooldown_ms": 30,
    "start_recovery_category": 205,
    "start_recovery_ms": 206,
    "duration_index": 40,
    "power_type": 41,
    "base_cost": 42,
    "cost_per_level": 43,
    "cost_per_second": 44,
    "cost_per_second_per_level": 45,
    "range_index": 46,
    "reagent_start": 52,
    "reagent_count_start": 60,
    "equipped_item_class": 68,
    "equipped_item_subclass_mask": 69,
    "equipped_item_inventory_mask": 70,
    "effect_start": 71,
    "name_offset": 136,
    "rank_offset": 153,
    "cost_percent": 204,
    "spell_family": 208,
    "family_flags_start": 209,
    "school_mask": 225,
    "rune_cost_id": 226,
    "effect_aura_start": 95,
    "effect_base_points_start": 80,
    "effect_misc_start": 110,
    "effect_family_flags_start": 122,
}

SPELL_FIELDS = 234


def dbc_string(strings: bytes, offset: int) -> str:
    if not 0 <= offset < len(strings):
        return ""
    end = strings.find(b"\0", offset)
    return strings[offset:end].decode("utf-8", errors="replace") if end >= 0 else ""


def indexed_rows(path: Path, minimum_fields: int) -> dict[int, tuple[int, ...]]:
    rows = read_wdbc(path, minimum_fields=minimum_fields).iter_integer_rows(minimum_fields)
    indexed = {}
    for row in rows:
        if not row[0]:
            continue
        if row[0] in indexed:
            raise ValueError(f"{path.name} has duplicate record ID {row[0]}")
        indexed[row[0]] = row
    return indexed


def float_value(bits: int) -> float:
    return struct.unpack("<f", struct.pack("<I", bits))[0]


def signed_value(bits: int) -> int:
    return struct.unpack("<i", struct.pack("<I", bits))[0]


def attack_spell_flags(row: tuple[int, ...]) -> tuple[bool, bool, bool]:
    """Match the old bot's DBC rule for offensive and damage-over-time spells."""
    direct = False
    dot = False
    for effect in range(3):
        effect_kind = row[FIELDS["effect_start"] + effect]
        if effect_kind in PET_LIFECYCLE_EFFECTS:
            return False, False, False
        if effect_kind in DIRECT_DAMAGE_EFFECTS:
            direct = True
        if effect_kind == SPELL_EFFECT_APPLY_AURA:
            aura = row[FIELDS["effect_aura_start"] + effect]
            if aura in (SPELL_AURA_PERIODIC_DAMAGE, SPELL_AURA_PERIODIC_LEECH):
                dot = True
    return direct or dot, dot, direct


def generate(dbc_dir: Path) -> dict:
    required = (
        "Spell.dbc", "SpellRange.dbc", "SpellCastTimes.dbc", "SpellDuration.dbc",
        "SpellRuneCost.dbc", "SkillLineAbility.dbc", "Talent.dbc", "TalentTab.dbc",
        "Item.dbc",
        "SpellShapeshiftForm.dbc",
    )
    paths = {name: dbc_dir / name for name in required}
    for path in paths.values():
        if not path.is_file():
            raise FileNotFoundError(f"missing spell catalogue source: {path}")

    spell_file = read_wdbc(paths["Spell.dbc"])
    spell_rows, spell_strings = spell_file.integer_rows(), spell_file.strings
    spell_bytes = spell_file.source
    if not spell_rows or spell_file.field_count != SPELL_FIELDS:
        raise ValueError(f"Spell.dbc must have {SPELL_FIELDS} fields")
    ranges = indexed_rows(paths["SpellRange.dbc"], minimum_fields=6)
    cast_times = indexed_rows(paths["SpellCastTimes.dbc"], minimum_fields=2)
    durations = indexed_rows(paths["SpellDuration.dbc"], minimum_fields=2)
    rune_costs = indexed_rows(paths["SpellRuneCost.dbc"], minimum_fields=5)
    item_rows = indexed_rows(paths["Item.dbc"], minimum_fields=7)
    shapeshift_forms = indexed_rows(paths["SpellShapeshiftForm.dbc"], minimum_fields=23)
    spell_by_id = {row[0]: row for row in spell_rows if row[0]}
    mount_spell_ids = sorted(
        row[0] for row in spell_rows
        if row[0] and any(
            row[FIELDS["effect_start"] + effect] == SPELL_EFFECT_APPLY_AURA
            and row[FIELDS["effect_aura_start"] + effect] == SPELL_AURA_MOUNTED
            for effect in range(3)
        )
    )

    # Get class spell IDs from learned abilities and all reviewed talent ranks.
    class_spells: dict[int, set[int]] = {class_id: set() for class_id in CLASS_IDS}
    ability_rows = read_wdbc(paths["SkillLineAbility.dbc"], minimum_fields=5).iter_integer_rows(5)
    for row in ability_rows:
        spell_id, class_mask = row[2], row[4]
        for class_id in CLASS_IDS:
            if class_mask & (1 << (class_id - 1)) and spell_id:
                class_spells[class_id].add(spell_id)

    talent_tabs = indexed_rows(paths["TalentTab.dbc"], minimum_fields=21)
    tab_classes = {
        tab_id: [class_id for class_id in CLASS_IDS if row[20] & (1 << (class_id - 1))]
        for tab_id, row in talent_tabs.items()
    }
    talents = read_wdbc(paths["Talent.dbc"], minimum_fields=9).iter_integer_rows(9)
    for row in talents:
        classes = tab_classes.get(row[1], [])
        for spell_id in row[4:9]:
            if spell_id in spell_by_id:
                for class_id in classes:
                    class_spells[class_id].add(spell_id)

    # Include every rank in a class spell's same-name rank family.
    by_name: dict[str, list[int]] = {}
    for spell_id, row in spell_by_id.items():
        name = dbc_string(spell_strings, row[FIELDS["name_offset"]])
        if name:
            by_name.setdefault(name, []).append(spell_id)
    for class_id, spell_ids in class_spells.items():
        for spell_id in tuple(spell_ids):
            row = spell_by_id.get(spell_id)
            if row is not None:
                name = dbc_string(spell_strings, row[FIELDS["name_offset"]])
                spell_ids.update(by_name.get(name, ()))

    for spell_ids in class_spells.values():
        spell_ids.intersection_update(spell_by_id)
    selected = set().union(*class_spells.values())
    selected.update(mount_spell_ids)
    family_members: dict[str, list[int]] = {}
    for spell_id in selected:
        row = spell_by_id[spell_id]
        spell_name = dbc_string(spell_strings, row[FIELDS["name_offset"]])
        if spell_name:
            family_members.setdefault(spell_name, []).append(spell_id)
    family_ids = {
        name: min(spell_ids) for name, spell_ids in family_members.items()
    }
    ordered_families = {}
    for name, spell_ids in family_members.items():
        def rank_number(spell_id: int) -> int:
            rank = dbc_string(spell_strings, spell_by_id[spell_id][FIELDS["rank_offset"]])
            match = re.fullmatch(r"Rank (\d+)", rank)
            return int(match.group(1)) if match else 0
        ordered_families[family_ids[name]] = sorted(
            spell_ids, key=lambda spell_id: (rank_number(spell_id), spell_id), reverse=True
        )
    records = []
    stealth_required_spells = []
    for spell_id in sorted(selected):
        row = spell_by_id.get(spell_id)
        if row is None:
            continue
        value = lambda key: row[FIELDS[key]]
        name = dbc_string(spell_strings, value("name_offset"))
        if value("attributes") & ONLY_STEALTHED_ATTRIBUTE:
            stealth_required_spells.append(spell_id)
        rank = dbc_string(spell_strings, value("rank_offset"))
        attack_spell, damage_over_time, direct_damage = attack_spell_flags(row)
        range_row = ranges.get(value("range_index"))
        cast_row = cast_times.get(value("cast_time_index"))
        duration_row = durations.get(value("duration_index"))
        rune_row = rune_costs.get(value("rune_cost_id"))
        if value("range_index") and range_row is None:
            raise ValueError(f"spell {spell_id} refers to missing range {value('range_index')}")
        if value("cast_time_index") and cast_row is None:
            raise ValueError(f"spell {spell_id} refers to missing cast time {value('cast_time_index')}")
        if value("duration_index") and duration_row is None:
            raise ValueError(f"spell {spell_id} refers to missing duration {value('duration_index')}")
        if value("rune_cost_id") and rune_row is None:
            raise ValueError(f"spell {spell_id} refers to missing rune cost {value('rune_cost_id')}")
        records.append({
            "id": spell_id,
            "name": name,
            "rank": rank,
            "family_id": family_ids.get(name, spell_id),
            "classes": [class_id for class_id in CLASS_IDS if spell_id in class_spells[class_id]],
            "power_type": signed_value(value("power_type")),
            "cost": {
                "base": value("base_cost"),
                "per_level": value("cost_per_level"),
                "percent": value("cost_percent"),
                "per_second": value("cost_per_second"),
                "per_second_per_level": value("cost_per_second_per_level"),
                "use_all_power": bool(value("attributes_ex") & 0x00000002),
            },
            "cooldown_ms": value("cooldown_ms"),
            "category_cooldown_ms": value("category_cooldown_ms"),
            "global_cooldown": {
                "category": value("start_recovery_category"),
                "duration_ms": value("start_recovery_ms"),
            },
            "cast_time_ms": (cast_row[1] if cast_row else (0 if value("cast_time_index") == 0 else None)),
            "duration_ms": (signed_value(duration_row[1]) if duration_row else (0 if value("duration_index") == 0 else None)),
            "range": ({
                "hostile_min": float_value(range_row[1]), "friendly_min": float_value(range_row[2]),
                "hostile_max": float_value(range_row[3]), "friendly_max": float_value(range_row[4]),
                "flags": range_row[5],
            } if range_row else None),
            "runes": ({
                "blood": rune_row[1], "frost": rune_row[2],
                "unholy": rune_row[3], "runic_power_gain": rune_row[4],
            } if rune_row else None),
            "reagents": [
                {"item": signed_value(row[FIELDS["reagent_start"] + i]),
                 "count": row[FIELDS["reagent_count_start"] + i]}
                for i in range(8) if row[FIELDS["reagent_start"] + i]
            ],
            "equipment": {
                "class": signed_value(row[FIELDS["equipped_item_class"]]),
                "subclass_mask": signed_value(row[FIELDS["equipped_item_subclass_mask"]]),
                "inventory_mask": signed_value(row[FIELDS["equipped_item_inventory_mask"]]),
            },
            "requirements": {
                key: value(key) for key in (
                    "stance_mask", "stance_exclude", "targets", "target_creature_type",
                    "spell_focus", "facing_flags", "caster_aura_state", "target_aura_state",
                    "caster_aura_state_not", "target_aura_state_not", "caster_aura_spell",
                    "target_aura_spell", "exclude_caster_aura_spell", "exclude_target_aura_spell",
                    "attributes", "attributes_ex", "attributes_ex2", "attributes_ex3",
                    "attributes_ex4", "attributes_ex5", "attributes_ex6", "attributes_ex7",
                )
            },
            "spell_family": value("spell_family"),
            "family_flags": list(row[FIELDS["family_flags_start"]:FIELDS["family_flags_start"] + 3]),
            "requires_combo_points": bool(value("attributes_ex") & 0x00500000),
            "cost_spell_modifiers": [
                {
                    "aura_type": row[FIELDS["effect_aura_start"] + effect],
                    "base_points": signed_value(row[FIELDS["effect_base_points_start"] + effect]),
                    "family_flags": list(row[
                        FIELDS["effect_family_flags_start"] + effect * 3:
                        FIELDS["effect_family_flags_start"] + effect * 3 + 3
                    ]),
                    "percent": row[FIELDS["effect_aura_start"] + effect] == 108,
                }
                for effect in range(3)
                if row[FIELDS["effect_aura_start"] + effect] in (107, 108)
                and signed_value(row[FIELDS["effect_misc_start"] + effect]) == 14
            ],
            "school_mask": value("school_mask"),
            "attack_spell": attack_spell,
            "damage_over_time": damage_over_time,
            "direct_damage": direct_damage,
        })

    stealth_aura_spells = sorted(
        row[0] for row in spell_rows
        if row[0] and STEALTH_AURA_TYPE in row[95:98]
    )
    if not records:
        raise ValueError("no class spells found in the supplied DBC files")
    return {
        "format_version": 2,
        "source": {
            "client_build": BUILD,
            "sha256": {name: hashlib.sha256(path.read_bytes()).hexdigest()
                       for name, path in paths.items()},
        },
        "classes": list(CLASS_IDS),
        "spells": records,
        "mount_spell_ids": mount_spell_ids,
        "spell_families": ordered_families,
        "items": {
            item_id: {"class": row[1], "subclass": row[2], "inventory_type": row[6]}
            for item_id, row in item_rows.items()
        },
        "shapeshift_forms": {
            form_id: {"flags": row[19], "attack_speed_ms": row[22]}
            for form_id, row in shapeshift_forms.items()
        },
        "stealth_required_spells": stealth_required_spells,
        "stealth_aura_spells": stealth_aura_spells,
    }


def travel_metadata(dbc_dir: Path, base_catalog: dict, acquisitions_path: Path) -> dict:
    """Add only travel evidence from the selected runtime assets and a narrow realm acquisition export."""
    source = json.loads(acquisitions_path.read_text())
    if source.get("format_version") != 1 or source.get("source_kind") != "deployed_world_read_only":
        raise ValueError("unverified mount acquisition evidence")
    spell_file = read_wdbc(dbc_dir / "Spell.dbc")
    if source["spell_dbc_sha256"] != hashlib.sha256(spell_file.source).hexdigest():
        raise ValueError("acquisition export and runtime Spell.dbc differ")
    rows = {row[0]: row for row in spell_file.integer_rows() if row[0]}
    deployed = generate(dbc_dir)
    base = {row["id"]: row for row in base_catalog["spells"]}
    actual = {row["id"]: row for row in deployed["spells"]}
    def compatible(spell: int) -> bool:
        return spell in base and spell in actual and base[spell] == actual[spell]
    def rank_granted(spell: int) -> int:
        row = rows.get(spell)
        if row is None: return 0
        # AzerothCore EffectLearnSkill: fixed skill steps times 75.
        return max((75 * (signed_value(row[80+j]) + 1) for j in range(3)
                    if row[71+j] in (44,118) and row[110+j] == 762
                    and row[74+j] == 1 and row[77+j] == 0 and 0 <= signed_value(row[80+j]) <= 3), default=0)
    player_mounts = {row[2] for row in read_wdbc(dbc_dir / "SkillLineAbility.dbc").integer_rows()
                     if row[1] == 777}
    riding = {row[0]:rank_granted(row[0]) for row in source["riding"]}
    paths: dict[int, set[tuple]] = {}
    for spell, level, skill, rank, *required in source["items"]:
        if skill == 762 and rank > 0 and level > 0:
            paths.setdefault(spell,set()).add((level,rank,tuple(sorted(set(x for x in required if x)))))
    for spell, teacher, level, skill, rank, *required in source["trainers"]:
        if teacher not in rows or level <= 0 or skill not in (0,762): continue
        if teacher != spell and not any(rows[teacher][71+j] == 36 and rows[teacher][116+j] == spell for j in range(3)): continue
        grant = max(rank if skill == 762 else 0, rank_granted(teacher), *(riding.get(x,0) for x in required))
        if grant > 0: paths.setdefault(spell,set()).add((level,grant,tuple(sorted(set(x for x in required if x)))))
    mounts = {}
    for spell in sorted(set(deployed["mount_spell_ids"]) & set(base_catalog["mount_spell_ids"])):
        row = rows[spell]
        speed = [signed_value(row[80+j])+1 for j in range(3) if row[71+j] == 6 and row[95+j] == 32 and row[74+j] == 1 and row[77+j] == 0]
        # Scripted or flight-capable effects and area restrictions cannot prove ground-only speed.
        conflicting = any(row[71+j] not in (0,6,77) or (row[71+j] == 6 and row[95+j] not in (78,32)) for j in range(3))
        if not compatible(spell) or len(speed)!=1 or speed[0]<=0 or conflicting or signed_value(row[224]) != 0:
            continue
        if paths.get(spell):
            mounts[spell] = {"ground_speed_percent":speed[0],"requirements":[{"level":max(level,row[39]),"riding_rank":rank,"required_spells":list(req)} for level,rank,req in sorted(paths[spell])]}
        elif (spell in player_mounts and actual[spell]["duration_ms"] == -1
              and all(row[71+j] == 0 or (row[86+j] == 1 and row[89+j] == 0) for j in range(3))
              # Acherus Deathcharger, reviewed quest 12687 reward and linked visual 50772.
              and (77 not in row[71:74] or spell == 48778)):
            mounts[spell] = {"ground_speed_percent":speed[0],"requirements":[],"player_mount_skill_line":True}
    forms = {}
    for spell, form, speed_source in ((783,3,5419),(2645,16,2645)):
        # AzerothCore HandleShapeshiftBoosts applies passive 5419 for Travel Form.
        if not compatible(spell) or speed_source not in rows:
            continue
        row, speed_row = rows[spell], rows[speed_source]
        speed = [signed_value(speed_row[80+j])+1 for j in range(3)
                 if speed_row[71+j]==6 and speed_row[95+j]==31 and speed_row[74+j]==1
                 and speed_row[77+j]==0 and speed_row[86+j]==1 and speed_row[89+j]==0]
        if (row[39]>0 and signed_value(row[224]) == 0 and len(speed)==1 and speed[0]>0
                and any(row[71+j]==6 and row[95+j]==36 and row[110+j]==form for j in range(3))):
            forms[spell] = {"level":row[39],"ground_speed_percent":speed[0]}
    area = read_wdbc(dbc_dir / "AreaTable.dbc"); wmo = read_wdbc(dbc_dir / "WMOAreaTable.dbc")
    if area.field_count != 36 or wmo.field_count != 28: raise ValueError("unsupported area DBC layout")
    areas = sorted((r[0],r[4]) for r in area.integer_rows() if r[0])
    overrides = sorted((signed_value(r[1]),signed_value(r[2]),signed_value(r[3]),r[9]&6) for r in wmo.integer_rows() if r[9]&6)
    if len({r[0] for r in areas})!=len(areas) or len({r[:3] for r in overrides})!=len(overrides): raise ValueError("ambiguous area identifiers")
    return {"format_version":1,"source":{"kind":source["source_kind"],"utc":source["source_utc"],"acquisition_sha256":hashlib.sha256(acquisitions_path.read_bytes()).hexdigest(),"sha256":{**deployed["source"]["sha256"], **{name:hashlib.sha256((dbc_dir/name).read_bytes()).hexdigest() for name in ("AreaTable.dbc","WMOAreaTable.dbc")}}},"mounts":mounts,"forms":forms,"environment":{"areas":areas,"wmo_overrides":overrides}}

def main() -> None:
    root = Path(__file__).parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dbc-dir", type=Path, required=True)
    parser.add_argument("--base-catalog", type=Path, help="preserve all existing catalog fields; update travel evidence only")
    parser.add_argument("--mount-requirements", type=Path, help="narrow deployed world acquisition export")
    parser.add_argument("--output", type=Path,
                        default=root / "crates/wow-policy/data/spell-catalog.json")
    args = parser.parse_args()
    if args.base_catalog and not args.mount_requirements:
        parser.error("--base-catalog requires --mount-requirements")
    catalog = json.loads(args.base_catalog.read_text()) if args.base_catalog else generate(args.dbc_dir)
    if args.mount_requirements:
        catalog["travel_metadata"] = travel_metadata(args.dbc_dir, catalog, args.mount_requirements)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(catalog, separators=(",", ":"), allow_nan=False) + "\n", encoding="utf-8")
    print(f"wrote metadata for {len(catalog['spells'])} player class spells to {args.output}")


if __name__ == "__main__":
    main()
