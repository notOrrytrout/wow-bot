"""Refresh reviewed positive party aura ranks from the matching WotLK server data."""
import argparse
import json
from pathlib import Path
import re
from dbc import read_wdbc


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("spell_dbc", type=Path)
    parser.add_argument("spell_ranks_sql", type=Path)
    args = parser.parse_args()
    catalog = Path(__file__).resolve().parents[1] / "crates/wow-policy/data/buff-families.json"
    data = json.loads(catalog.read_text())
    ranks = {int(spell): (int(root), int(rank)) for root, spell, rank in
             re.findall(r"^\((\d+),(\d+),(\d+)\)[,;]", args.spell_ranks_sql.read_text(), re.M)}
    party = {s["spell"]: s for p in data["policies"] if p.get("party") for s in p["spells"]}
    seen = set()
    for row in read_wdbc(args.spell_dbc, minimum_fields=74).iter_integer_rows(74):
        spell = row[0]
        if spell not in party:
            continue
        if not any(effect in (6, 35, 65) for effect in row[71:74]):
            raise ValueError(f"not a reviewed positive aura: {spell}")
        root, rank = ranks.get(spell, (spell, 1))  # unranked spells have their own chain
        if rank != party[spell]["rank"]:
            raise ValueError(f"rank mismatch: {spell}")
        exempt = row[4] & 0x02000000 or row[6] & 8 or row[7] & 0x08000000
        party[spell].update(chain_root=root, min_target_level=1 if exempt else max(1, row[39] - 10))
        seen.add(spell)
    if seen != set(party):
        raise ValueError("missing Spell.dbc rows")
    catalog.write_text(json.dumps(data, separators=(",", ":")) + "\n")


if __name__ == "__main__":
    main()
