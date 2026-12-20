"""Read literal tuples from MySQL dump INSERTs without evaluating SQL."""
from __future__ import annotations

import re
from collections.abc import Callable, Iterator
from pathlib import Path

_INSERT = re.compile(
    r"^\s*INSERT\s+INTO\s+(?:`([^`]+)`|(\w+))\s*(?:\(([^)]*)\)\s*)?VALUES\b",
    re.IGNORECASE,
)
_ESCAPES = {"0": "\0", "b": "\b", "n": "\n", "r": "\r", "t": "\t", "Z": "\x1a"}


def insert_rows(
    path: Path,
    table: str | None = None,
    *,
    columns: tuple[str | None, ...] | Callable[[], list[str]] | None = None,
) -> Iterator[list[str | None]]:
    """Stream literal rows from the requested table (or a single-table dump)."""
    with path.open(encoding="utf-8", errors="replace") as stream:
        active = False
        row = None
        value: list[str] = []
        quoted = escaped = was_quoted = False
        needs_row = False
        order = None
        for line_no, line in enumerate(stream, 1):
            if not active:
                match = _INSERT.match(line)
                if match is None or (table is not None and (match[1] or match[2]).casefold() != table.casefold()):
                    continue
                order = None
                if match[3] is not None and columns is not None:
                    provided = [name.strip().strip("`").casefold() for name in match[3].split(",")]
                    if len(set(provided)) != len(provided):
                        raise ValueError(f"{path}:{line_no}: duplicate INSERT columns")
                    by_name = {name: index for index, name in enumerate(provided)}
                    expected = columns() if callable(columns) else columns
                    if any(name is not None and name.casefold() not in by_name for name in expected):
                        raise ValueError(f"{path}:{line_no}: required INSERT columns are missing")
                    order = [
                        None if name is None else by_name[name.casefold()]
                        for name in expected
                    ]
                    width = len(provided)
                line = line[match.end():]
                active = needs_row = True
            i = 0
            while i < len(line):
                ch = line[i]
                i += 1
                if quoted:
                    if escaped:
                        value.append(_ESCAPES.get(ch, ch))
                        escaped = False
                    elif ch == "\\":
                        escaped = True
                    elif ch == "'":
                        if i < len(line) and line[i] == "'":
                            value.append("'")
                            i += 1
                        else:
                            quoted = False
                    else:
                        value.append(ch)
                elif row is None:
                    if ch.isspace():
                        continue
                    if ch == "(" and needs_row:
                        row = []
                    elif ch == "," and not needs_row:
                        needs_row = True
                    elif ch == ";" and not needs_row:
                        active = False
                        break
                    else:
                        raise ValueError(f"{path}:{line_no}: expected a row or statement delimiter")
                elif ch == "'" and not value and not was_quoted:
                    quoted = was_quoted = True
                elif ch in ",)":
                    raw = "".join(value)
                    if not was_quoted:
                        raw = raw.strip()
                        if not raw:
                            raise ValueError(f"{path}:{line_no}: empty SQL value")
                    row.append(None if not was_quoted and raw.upper() == "NULL" else raw)
                    value.clear()
                    was_quoted = False
                    if ch == ")":
                        if order is not None:
                            if len(row) != width:
                                raise ValueError(f"{path}:{line_no}: INSERT row width differs from its header")
                            yield [None if index is None else row[index] for index in order]
                        else:
                            yield row
                        row = None
                        needs_row = False
                elif not was_quoted and (value or not ch.isspace()) and ch not in "('":
                    value.append(ch)
                elif not ch.isspace():
                    raise ValueError(f"{path}:{line_no}: expected a value delimiter")
        if active:
            raise ValueError(f"{path}: truncated INSERT statement")
