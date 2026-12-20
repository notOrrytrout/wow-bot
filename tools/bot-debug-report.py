#!/usr/bin/env python3
"""Summarize WoW Bot's local capture without exporting packet bodies or identities."""

import argparse
from collections import Counter
import heapq
import json
from pathlib import Path
import sys

MAX_LINE_BYTES = 64 * 1024
MAX_RECORDS = 500_000
MAX_DIAGNOSTIC_RUNS = 4096
MAX_RUN_ID_LENGTH = 256
STREAMS = frozenset(("bot", "bot_mirror", "player", "world", "proxy", "headless"))
DIRECTIONS = frozenset(("C2S", "S2C"))


def uint(value, limit):
    return type(value) is int and 0 <= value <= limit


def records(path):
    with path.open("rb") as source:
        for _ in range(MAX_RECORDS):
            line = source.readline(MAX_LINE_BYTES + 1)
            if not line:
                return
            if len(line) > MAX_LINE_BYTES:
                raise ValueError("a record exceeds the 64 KiB limit")
            if not line.endswith(b"\n"):
                yield None
                return
            try:
                record = json.loads(line)
            except (ValueError, RecursionError):
                record = None
            yield record if isinstance(record, dict) else None
        if source.read(1):
            raise ValueError("capture exceeds the record limit; select a shorter capture")


def action_summary(path, timeline_limit):
    summary = dict(status="incomplete", malformed=0, packets=0, marks=0,
                   positions=0, redacted=0, truncated=0, first_ms=None, last_ms=None)
    timeline = []
    counts = Counter()
    started = stopped = False
    for row in records(path):
        event = row.get("event") if row else None
        if event == "start" and not started and not stopped:
            started = True
        elif event == "stop" and started and not stopped:
            stopped = True
        elif not started or stopped:
            summary["malformed"] += 1
        elif event == "mark":
            summary["marks"] += 1
        elif event == "position":
            summary["positions"] += 1
        elif event == "packet":
            stamp, opcode, size = (row.get(key) for key in ("unix_ms", "opcode", "body_len"))
            stream, direction = row.get("stream"), row.get("direction")
            if not (uint(stamp, (1 << 64) - 1) and uint(opcode, (1 << 32) - 1)
                    and uint(size, (1 << 32) - 1)
                    and isinstance(stream, str) and isinstance(direction, str)
                    and direction in DIRECTIONS):
                summary["malformed"] += 1
                continue
            stream = stream if stream in STREAMS else "other"
            summary["packets"] += 1
            summary["redacted"] += row.get("redaction_reason") is not None
            summary["truncated"] += row.get("body_truncated") is True
            first, last = summary["first_ms"], summary["last_ms"]
            summary["first_ms"] = stamp if first is None else min(stamp, first)
            summary["last_ms"] = stamp if last is None else max(stamp, last)
            counts[stream, direction, opcode] += 1
            if timeline_limit:
                # Keep the earliest samples even when two capture writers
                # record their packets out of timestamp order.
                row_key = (-stamp, -summary["packets"])
                if len(timeline) < timeline_limit or row_key > timeline[0][:2]:
                    entry = (*row_key, dict(at_ms=stamp, stream=stream, direction=direction,
                                           opcode=opcode, bytes=size))
                    if len(timeline) < timeline_limit:
                        heapq.heappush(timeline, entry)
                    else:
                        heapq.heapreplace(timeline, entry)
        else:
            summary["malformed"] += 1
    if started and stopped and not summary["malformed"]:
        summary["status"] = "closed"
    summary["top_packets"] = [
        dict(stream=key[0], direction=key[1], opcode=key[2], count=count)
        for key, count in sorted(counts.items(), key=lambda item: (-item[1], item[0]))[:25]
    ]
    summary["timeline"] = [entry[2] for entry in sorted(timeline, reverse=True)]
    summary["timeline_omitted"] = summary["packets"] - len(timeline)
    return summary


def diagnostic_summary(path, first_ms, last_ms):
    summary = dict(records=0, within_packet_window=0, malformed=0, sequence_gaps=0,
                   sequence_restarts=0, run_starts=0)
    latest_by_run = {}
    for row in records(path):
        if not (row and type(row.get("format_version")) is int and row["format_version"] == 1
                and uint(row.get("unix_ms"), (1 << 64) - 1)
                and uint(row.get("sequence"), (1 << 64) - 1) and row["sequence"] > 0
                and isinstance(row.get("run_id"), str)
                and 0 < len(row["run_id"]) <= MAX_RUN_ID_LENGTH):
            summary["malformed"] += 1
            continue
        run = row["run_id"]
        if run not in latest_by_run and len(latest_by_run) >= MAX_DIAGNOSTIC_RUNS:
            raise ValueError("diagnostics exceed the run limit; select a shorter capture")
        summary["records"] += 1
        stamp, sequence = row["unix_ms"], row["sequence"]
        if first_ms is not None and first_ms <= stamp <= last_ms:
            summary["within_packet_window"] += 1
        if row.get("record_type") == "run_started":
            summary["run_starts"] += 1
        previous = latest_by_run.get(run)
        if previous is None:
            latest_by_run[run] = sequence
        elif sequence > previous:
            summary["sequence_gaps"] += sequence - previous - 1
            latest_by_run[run] = sequence
        else:
            # A late/duplicate row must not lower the high-water mark and
            # make the next normal record count the same gap again.
            summary["sequence_restarts"] += 1
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--action", required=True, type=Path, help="completed Action Log JSONL")
    parser.add_argument("--diagnostic", action="append", default=[], type=Path,
                        help="optional matching structured JSONL stream; repeat as needed")
    parser.add_argument("--timeline", type=int, default=30, help="packet samples, 0–200")
    args = parser.parse_args()
    if not 0 <= args.timeline <= 200 or len(args.diagnostic) > 12:
        parser.error("use 0–200 timeline entries and at most 12 diagnostics streams")
    try:
        action = action_summary(args.action, args.timeline)
        diagnostics = [
            diagnostic_summary(path, action["first_ms"], action["last_ms"])
            for path in args.diagnostic
        ]
    except (OSError, ValueError) as error:
        reason = str(error) if isinstance(error, ValueError) else (error.strerror or "read failed")
        print(f"bot-debug-report: {reason}", file=sys.stderr)
        return 1
    origin = action.pop("first_ms")
    last = action.pop("last_ms")
    action["packet_window_ms"] = None if origin is None else last - origin
    for packet in action["timeline"]:
        packet["offset_ms"] = packet.pop("at_ms") - origin
    json.dump(dict(format_version=1, action=action, diagnostics=diagnostics), sys.stdout, indent=2)
    print()
    complete = action["status"] == "closed" and not any(item["malformed"] for item in diagnostics)
    return 0 if complete else 2


if __name__ == "__main__":
    sys.exit(main())
