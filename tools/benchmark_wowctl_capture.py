#!/usr/bin/env python3
"""Compare release wowctl builds on synthetic, entirely offline capture streams."""
import argparse
import hashlib
import json
from pathlib import Path
import os
import sys
import statistics
import subprocess
import tempfile
import time

PROFILES = {
    "idle": (3, 30), "light": (25, 30), "test4": (83, 30),
    "busy": (250, 30), "stress": (1000, 30), "sustained": (100, 300),
}
STREAMS = ("navigation", "movement-heartbeats", "transitions", "network")


def run(binary, rate, duration):
    with tempfile.TemporaryDirectory(prefix="wowctl-capture-bench-") as directory:
        root = Path(directory).resolve()
        output = root / "bundle"
        log = root / "logs"
        files = []
        for stream in STREAMS:
            path = log / stream / "7.jsonl"
            path.parent.mkdir(parents=True)
            files.append(path.open("ab"))
        proc = None
        try:
            # Seed an initial entry in every stream. Writes are batched at 20 Hz
            # with deterministic timestamps and sequence numbers.
            def write(i):
                stream = i % len(files)
                record = dict(format_version=1, run_id="synthetic", lane=7,
                              unix_ms=10000 + i, sequence=i // len(files) + 1,
                              record_type="movement_step_selected",
                              movement_id=1 + i // 80,
                              **{"from":{"x": 1, "y": 2, "z": 3}, "to":{"x": 2, "y": 2, "z": 3}})
                files[stream].write((json.dumps(record, separators=(",", ":")) + "\n").encode())

            for i in range(len(files)):
                write(i)
            for file in files:
                file.flush()
            flags = subprocess.check_output([str(binary), "--help"], text=True)
            duration_flag = "--duration" if "--duration" in flags else "--timeout"  # legacy baseline capture duration
            start = time.monotonic()
            response = (root / "stdout").open("w+")
            errors = (root / "stderr").open("w+")
            proc = subprocess.Popen(
                [str(binary), "--home", str(root),
                 "debug", "capture", "--offline", "--lane", "7", "--run", "synthetic",
                 "--limit", "10000", duration_flag, str(duration), "--output", str(output), "--json"],
                stdout=response, stderr=errors, text=True)
            index = len(files)
            for tick in range(1, duration * 20 - 9):
                until = start + tick / 20
                time.sleep(max(0., until - time.monotonic()))
                goal = len(files) + rate * tick // 20
                while index < goal:
                    write(index)
                    index += 1
                for file in files:
                    file.flush()
            # Wait for actual child exit. The requested capture duration is
            # measurement data, and elapsed silence is not a test result.
            _, status, usage_sample = os.wait4(proc.pid, 0)
            proc.returncode = os.waitstatus_to_exitcode(status)
            response.seek(0)
            errors.seek(0)
            stdout, stderr = response.read(), errors.read()
            response.close()
            errors.close()
            if proc.returncode:
                raise RuntimeError(stderr)
        finally:
            # Explicit cancellation or harness exception stops the owned child.
            if proc is not None and proc.poll() is None:
                proc.kill()
                proc.wait()
            for file in files:
                file.close()
        usage = {"user_s": usage_sample.ru_utime, "system_s": usage_sample.ru_stime,
                 "rss_bytes": usage_sample.ru_maxrss * (1 if sys.platform == "darwin" else 1024)}
        usage["completion_delay_ms"] = max(0., (time.monotonic() - start - duration) * 1000)
        report = json.loads(stdout)
        raw = (output / "events.jsonl").read_bytes()
        # JSON object member ordering is not part of the CLI schema. Compare
        # canonical record bytes without reordering the sequence of records.
        canonical = b"".join(
            json.dumps(json.loads(line), sort_keys=True, separators=(",", ":")).encode() + b"\n"
            for line in raw.splitlines()
        )
        return {"usage": usage, "sent": index, "retained": report["records"],
                "counters": report.get("capture_performance"),
                "quality": json.loads((output / "quality.json").read_text()),
                "digest": hashlib.sha256(canonical).hexdigest(),
                "raw_digest": hashlib.sha256(raw).hexdigest()}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", type=Path, required=True)
    parser.add_argument("--candidate", type=Path)
    parser.add_argument("--profile", choices=PROFILES, default="test4")
    parser.add_argument("--runs", type=int, default=3)
    parser.add_argument("--seconds", type=int, help="override fixture duration for smoke testing")
    args = parser.parse_args()
    rate, duration = PROFILES[args.profile]
    duration = args.seconds if args.seconds is not None else duration
    if duration < 1 or args.runs < 1:
        parser.error("positive duration and repetitions required")
    results = {}
    for label, binary in (("baseline", args.baseline), ("candidate", args.candidate)):
        if binary is None:
            continue
        trials = [run(binary.resolve(), rate, duration) for _ in range(args.runs)]
        keys = set.intersection(*(set(t["usage"]) for t in trials))
        results[label] = {"median": {k: statistics.median(t["usage"][k] for t in trials)
                                     for k in sorted(keys)}, "trials": trials}
    signatures = {(trial["digest"], json.dumps(trial["quality"], sort_keys=True))
                  for result in results.values() for trial in result["trials"]}
    print(json.dumps({"profile": args.profile, "rate": rate, "seconds": duration,
                      "output_equivalent": len(signatures) == 1, **results}, indent=2))
    return 0 if len(signatures) == 1 else 1


if __name__ == "__main__":
    raise SystemExit(main())
