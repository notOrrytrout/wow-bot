#!/usr/bin/env python3
"""Validate and record explicit, revision-specific offline check results.

Never executes checks or discovers source/fixture files. Inputs are assertions from
an authorized reviewer, not independent evidence of execution.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import tempfile
from typing import Any

SCHEMA_VERSIONS = {1, 2}
COMMIT = re.compile(r"(?:[0-9a-f]{40}|[0-9a-f]{64})\Z")
CHECK_ID = re.compile(r"[a-z][a-z0-9_.-]{0,79}\Z")
WORKTREES = {"clean", "dirty", "unknown"}
STATUSES = {"passed", "failed", "skipped", "not-run"}
FIXTURES = {"not-required", "available", "unavailable", "unknown"}
PLATFORMS = {"linux", "macos", "windows", "other", "unknown"}
ARCHITECTURES = {"x86_64", "aarch64", "x86", "other", "unknown"}
MODES = {"test", "build", "check", "lint", "format", "review", "other"}
PROFILES = {"dev", "test", "release", "not-applicable", "unknown"}
LOCK_KINDS = {"sha256", "not-applicable", "unknown"}
SHA256 = re.compile(r"[0-9a-f]{64}\Z")


class EvidenceError(ValueError):
    """Input cannot be represented by the evidence schema."""


def _fields(obj: Any, expected: set[str], label: str) -> dict[str, Any]:
    if not isinstance(obj, dict) or set(obj) != expected:
        raise EvidenceError(f"{label}: expected exactly {', '.join(sorted(expected))}")
    return obj


def _choice(value: Any, choices: set[str], label: str) -> str:
    if not isinstance(value, str) or value not in choices:
        raise EvidenceError(f"{label}: expected one of {', '.join(sorted(choices))}")
    return value


def _count(value: Any, label: str) -> int:
    if type(value) is not int or value < 0:
        raise EvidenceError(f"{label}: expected a nonnegative integer")
    return value


def _commit(value: Any, label: str) -> str:
    if not isinstance(value, str) or not COMMIT.fullmatch(value):
        raise EvidenceError(f"{label}: expected complete lowercase Git object ID (40 or 64 hex characters)")
    return value


def validate_report(report: Any, *, expected_commit: str | None = None,
                    require_clean: bool = False) -> dict[str, Any]:
    """Validate and return a canonicalized copy, ordered by check ID.

    A dirty or unknown worktree must not be interpreted as an exact committed
    tree; require_clean lets consumers enforce that stronger claim.
    """
    root = _fields(report, {"schema_version", "revision", "context", "checks"}, "report")
    version = root["schema_version"]
    if type(version) is not int or version not in SCHEMA_VERSIONS:
        raise EvidenceError("schema_version: unsupported version")
    revision = _fields(root["revision"], {"commit", "worktree"}, "revision")
    commit = _commit(revision["commit"], "revision.commit")
    worktree = _choice(revision["worktree"], WORKTREES, "revision.worktree")
    if expected_commit is not None and commit != _commit(expected_commit, "expected commit"):
        raise EvidenceError("revision.commit: does not match expected commit")
    if require_clean and worktree != "clean":
        raise EvidenceError("revision.worktree: exact committed-tree evidence requires a clean worktree")
    context = _fields(root["context"], {"platform", "architecture", "dependency_lock"}, "context")
    platform = _choice(context["platform"], PLATFORMS, "context.platform")
    arch = _choice(context["architecture"], ARCHITECTURES, "context.architecture")
    lock = _fields(context["dependency_lock"], {"kind", "digest"}, "context.dependency_lock")
    lock_kind = _choice(lock["kind"], LOCK_KINDS, "context.dependency_lock.kind")
    digest = lock["digest"]
    if lock_kind == "sha256":
        if not isinstance(digest, str) or not SHA256.fullmatch(digest):
            raise EvidenceError("context.dependency_lock.digest: expected lowercase SHA-256 digest")
    elif digest is not None:
        raise EvidenceError("context.dependency_lock.digest: must be null when identity is unknown or not applicable")
    if not isinstance(root["checks"], list) or not root["checks"]:
        raise EvidenceError("checks: expected a nonempty array")
    checks = []
    seen = set()
    for index, raw in enumerate(root["checks"]):
        prefix = f"checks[{index}]"
        check = _fields(raw, {"id", "status", "fixture", "mode", "profile", "counts", "note"}, prefix)
        check_id = check["id"]
        if not isinstance(check_id, str) or not CHECK_ID.fullmatch(check_id):
            raise EvidenceError(f"{prefix}.id: invalid check ID")
        if check_id in seen:
            raise EvidenceError(f"{prefix}.id: duplicate check ID")
        seen.add(check_id)
        status_choices = STATUSES | {"cancelled"} if version == 2 else STATUSES
        status = _choice(check["status"], status_choices, f"{prefix}.status")
        fixture = _choice(check["fixture"], FIXTURES, f"{prefix}.fixture")
        mode = _choice(check["mode"], MODES, f"{prefix}.mode")
        profile = _choice(check["profile"], PROFILES, f"{prefix}.profile")
        note = check["note"]
        if not isinstance(note, str) or len(note) > 240 or any(ord(c) < 32 for c in note):
            raise EvidenceError(f"{prefix}.note: expected short single-line text")
        if status in {"skipped", "not-run", "cancelled"} and not note.strip():
            raise EvidenceError(f"{prefix}.note: required for a skipped, unexecuted or cancelled check")
        if status == "passed" and fixture in {"unavailable", "unknown"}:
            raise EvidenceError(f"{prefix}: cannot mark a check passed without its required fixture")
        counts = check["counts"]
        canonical_counts = None
        if counts is not None:
            if status in {"skipped", "not-run"}:
                raise EvidenceError(f"{prefix}: an unexecuted check cannot have execution counts")
            count_fields = _fields(counts, {"passed", "failed", "skipped"}, f"{prefix}.counts")
            canonical_counts = {key: _count(count_fields[key], f"{prefix}.counts.{key}")
                                for key in ("passed", "failed", "skipped")}
            if status == "passed" and (canonical_counts["failed"] != 0 or canonical_counts["passed"] == 0):
                raise EvidenceError(f"{prefix}: passed test suite must have a positive pass count and zero failures")
        checks.append({"id": check_id, "status": status, "fixture": fixture,
                       "mode": mode, "profile": profile, "counts": canonical_counts, "note": note})
    return {"schema_version": version, "revision": {"commit": commit, "worktree": worktree},
            "context": {"platform": platform, "architecture": arch,
                        "dependency_lock": {"kind": lock_kind, "digest": digest}},
            "checks": sorted(checks, key=lambda item: item["id"])}


def canonical_json(report: Any, **options: Any) -> str:
    """Stable, human-reviewable JSON; same assertions produce identical bytes."""
    return json.dumps(validate_report(report, **options), indent=2, sort_keys=True,
                      ensure_ascii=False, allow_nan=False) + "\n"


def _unique_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result = {}
    for key, value in pairs:
        if key in result:
            raise EvidenceError("duplicate JSON object key")
        result[key] = value
    return result


def load_report(path: Path) -> Any:
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_object)


def record_report(source: Path, destination: Path, **options: Any) -> None:
    """Write only after full validation; use an atomic same-directory replacement."""
    payload = canonical_json(load_report(source), **options)
    temporary = None
    try:
        with tempfile.NamedTemporaryFile(mode="wb", prefix=".validation-evidence-",
                                         dir=destination.parent, delete=False) as handle:
            temporary = Path(handle.name)
            handle.write(payload.encode("utf-8"))
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(temporary, destination)
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("validate", "record"):
        sub = commands.add_parser(name)
        sub.add_argument("input", type=Path)
        sub.add_argument("--expected-commit")
        sub.add_argument("--require-clean", action="store_true")
        if name == "record":
            sub.add_argument("output", type=Path)
    args = parser.parse_args(argv)
    options = {"expected_commit": args.expected_commit, "require_clean": args.require_clean}
    try:
        if args.command == "validate":
            validate_report(load_report(args.input), **options)
        else:
            record_report(args.input, args.output, **options)
    except (EvidenceError, OSError, UnicodeError, json.JSONDecodeError) as exc:
        parser.exit(1, f"validation evidence: {exc}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
