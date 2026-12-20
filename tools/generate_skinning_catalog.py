#!/usr/bin/env python3
"""Generate normal Skinning template IDs from AzerothCore's creature_template SQL."""
import argparse
import hashlib
from pathlib import Path

from build_world_knowledge import as_int, indexes, rows

# CreatureTemplate::GetRequiredLootSkill and SharedDefines.h
SPECIAL_SKIN_TYPE_FLAGS = 0x100 | 0x200 | 0x8000


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("creature_template", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    columns = indexes(args.creature_template, ["entry", "skinloot", "type_flags"])
    entries = sorted({
        as_int(row[columns["entry"]])
        for row in rows(args.creature_template)
        if as_int(row[columns["entry"]]) > 0
        and as_int(row[columns["skinloot"]]) > 0
        and not as_int(row[columns["type_flags"]]) & SPECIAL_SKIN_TYPE_FLAGS
    })
    source_hash = hashlib.sha256(args.creature_template.read_bytes()).hexdigest()
    data = f"// Generated from creature_template.sql (SHA256 {source_hash}).\n"
    data += "&[\n"
    for start in range(0, len(entries), 12):
        data += "    " + ", ".join(map(str, entries[start:start + 12])) + ",\n"
    args.output.write_text(data + "]\n", encoding="utf-8")
    print(f"{len(entries)} normal Skinning template IDs")


if __name__ == "__main__":
    main()
