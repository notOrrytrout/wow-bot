#!/usr/bin/env python3
"""Generate compact AzerothCore creature template rank intervals from a reviewed SQL dump."""
import argparse
import hashlib
from pathlib import Path

from build_world_knowledge import indexes, rows

# CreatureEliteType in SharedDefines.h; rank 5 is explicitly unknown.
KNOWN_RANKS = {
    0: "Normal",
    1: "Elite",
    2: "RareElite",
    3: "WorldBoss",
    4: "Rare",
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("creature_template", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    columns = indexes(args.creature_template, ["entry", "rank"])
    ranks = {}
    for row in rows(args.creature_template):
        entry = int(row[columns["entry"]])
        rank = int(row[columns["rank"]])
        if not 0 < entry <= 0xFFFFFFFF or entry in ranks:
            raise ValueError(f"invalid or duplicate creature template entry {entry}")
        ranks[entry] = rank

    intervals = []
    for entry, rank in sorted(ranks.items()):
        if rank not in KNOWN_RANKS:
            continue
        if intervals and intervals[-1][1] + 1 == entry and intervals[-1][2] == rank:
            start, _, _ = intervals[-1]
            intervals[-1] = (start, entry, rank)
        else:
            intervals.append((entry, entry, rank))

    source_hash = hashlib.sha256(args.creature_template.read_bytes()).hexdigest()
    lines = [
        f"// Generated from creature_template.sql (SHA256 {source_hash}).",
        "// Rank discriminants from SharedDefines.h: CreatureEliteType.",
        "&[",
    ]
    for start, end, rank in intervals:
        lines.append(f"    ({start}, {end}, {rank}),")
    lines.extend(["]", ""])
    args.output.write_text("\n".join(lines), encoding="utf-8")
    print(f"{sum(end - start + 1 for start, end, _ in intervals)} known ranks in {len(intervals)} intervals")


if __name__ == "__main__":
    main()
