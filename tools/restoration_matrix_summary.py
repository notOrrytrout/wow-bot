#!/usr/bin/env python3
"""Check or reconcile only the derived restoration matrix summary.

The behavior rows and their dispositions are the sole source of truth. This
utility neither evaluates capability content nor changes row statuses.
"""
from __future__ import annotations

import argparse
from collections import Counter
import json
import os
from pathlib import Path
import tempfile


class MatrixError(ValueError):
    pass


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise MatrixError("duplicate JSON key")
        result[key] = value
    return result


def derived_summary(matrix):
    if not isinstance(matrix, dict) or type(matrix.get("schema_version")) is not int or matrix["schema_version"] != 1:
        raise MatrixError("unsupported matrix schema")
    rows = matrix.get("behaviors")
    if not isinstance(rows, list):
        raise MatrixError("behaviors must be an array")
    ids = set()
    counts = Counter()
    for row in rows:
        if not isinstance(row, dict):
            raise MatrixError("behavior row must be an object")
        identifier = row.get("id")
        if type(identifier) not in (int, str) or not str(identifier).strip():
            raise MatrixError("behavior row must have a nonempty id")
        if identifier in ids:
            raise MatrixError("duplicate behavior id")
        ids.add(identifier)
        disposition = row.get("disposition")
        if not isinstance(disposition, str) or not disposition.strip() or disposition != disposition.strip():
            raise MatrixError("behavior row requires a nonempty disposition")
        counts[disposition] += 1
    return dict(sorted(counts.items()))


def summary_matches(matrix):
    expected = derived_summary(matrix)
    summary = matrix.get("summary")
    return (isinstance(summary, dict) and all(type(value) is int and value >= 0 for value in summary.values())
            and summary == expected)


def load_matrix(path):
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_object)


def reconcile(path):
    matrix = load_matrix(path)
    if summary_matches(matrix):
        return False
    matrix["summary"] = derived_summary(matrix)
    payload = (json.dumps(matrix, indent=2, ensure_ascii=False, allow_nan=False) + "\n").encode("utf-8")
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="wb", prefix=".matrix-summary-", dir=path.parent, delete=False) as stream:
            temporary = Path(stream.name)
            stream.write(payload)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)
    return True


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("matrix", type=Path, nargs="?", default=Path("docs/RESTORATION_MATRIX.json"))
    parser.add_argument("--write", action="store_true", help="reconcile the derived summary only; default checks consistency")
    args = parser.parse_args(argv)
    try:
        if args.write:
            reconcile(args.matrix)
        elif not summary_matches(load_matrix(args.matrix)):
            parser.exit(1, "restoration matrix summary differs from row dispositions\n")
    except (OSError, ValueError) as error:
        parser.exit(1, f"restoration matrix validation failed: {type(error).__name__}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
