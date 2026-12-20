#!/usr/bin/env python3
"""Build stock Disenchant, Milling, and Prospecting item eligibility."""
import argparse
import hashlib
from pathlib import Path

from build_world_knowledge import as_int, indexes, rows

PROSPECTABLE = 0x00040000
MILLABLE = 0x20000000


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("world_sql", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    kinds = ("DISENCHANT", "MILLING", "PROSPECTING")
    sources = [args.world_sql / f"{name.lower()}_loot_template.sql" for name in kinds]
    loot_ids = {}
    for kind, path in zip(kinds, sources):
        column = indexes(path, ["Entry"])["Entry"]
        loot_ids[kind] = {as_int(row[column]) for row in rows(path)}
    items = args.world_sql / "item_template.sql"
    columns = indexes(items, [
        "entry", "class", "Quality", "Flags", "RequiredSkillRank",
        "RequiredDisenchantSkill", "DisenchantID",
    ])
    eligible = {kind: {} for kind in kinds}
    for row in rows(items):
        get = lambda key: as_int(row[columns[key]])
        item = get("entry")
        if item <= 0:
            continue
        rank = get("RequiredSkillRank")
        for name, flag in (("MILLING", MILLABLE), ("PROSPECTING", PROSPECTABLE)):
            if get("Flags") & flag and item in loot_ids[name] and 0 <= rank <= 65535:
                eligible[name][item] = rank
        rank = get("RequiredDisenchantSkill")
        loot = get("DisenchantID")
        if (0 <= rank <= 65535 and get("class") in (2, 4) and 2 <= get("Quality") <= 4
                and loot > 0 and loot in loot_ids["DISENCHANT"]):
            eligible["DISENCHANT"][item] = rank

    result = ["// Generated from stock SQL with tools/generate_profession_processing.py."]
    for path in [items, *sources]:
        result.append(f"// {path.name} SHA256 {hashlib.sha256(path.read_bytes()).hexdigest()}")
    for kind in kinds:
        result.append(f"const {kind}_ITEMS: &[(u32, u16)] = &[")
        entries = sorted(eligible[kind].items())
        for n in range(0, len(entries), 8):
            result.append("    " + ", ".join(f"({item}, {rank})" for item, rank in entries[n:n+8]) + ",")
        result.append("];")
        print(f"{kind}: {len(entries)} verified item definitions")
    args.output.write_text("\n".join(result) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
