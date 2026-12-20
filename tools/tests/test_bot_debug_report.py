import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

TOOL = Path(__file__).resolve().parents[1] / "bot-debug-report.py"


class BotDebugReportTests(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)

    def write_jsonl(self, name, rows):
        path = self.root / name
        path.write_text("".join(json.dumps(row) + "\n" for row in rows))
        return path

    def run_report(self, action, *args):
        return subprocess.run([sys.executable, "-B", str(TOOL), "--action", str(action), *args],
                              text=True, capture_output=True, check=False)

    def test_correlates_without_leaking_packet_body_or_identity(self):
        first = dict(event="packet", stream="bot", direction="C2S", unix_ms=90,
                     opcode=4, body_len=6, body_hex="SECRET", fingerprint="SECRET_HASH")
        second = dict(first, unix_ms=105, stream="world", direction="S2C",
                      redaction_reason="PRIVATE", body_truncated=True)
        capture = self.write_jsonl("PRIVATE_FILE", [
            dict(event="start", account="PRIVATE_ACCOUNT"), first, second,
            dict(event="mark", label="PRIVATE_MARK"), dict(event="stop"),
        ])
        diagnostics = self.write_jsonl("diagnostics", [
            dict(format_version=1, sequence=1, unix_ms=89, record_type="run_started",
                 run_id="PRIVATE_RUN", lane=3),
            dict(format_version=1, sequence=3, unix_ms=100, record_type="PRIVATE_EVENT",
                 run_id="PRIVATE_RUN", lane=3, payload="PRIVATE_PAYLOAD"),
        ])
        result = self.run_report(capture, "--diagnostic", str(diagnostics))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("PRIVATE", result.stdout)
        self.assertNotIn("SECRET", result.stdout)
        report = json.loads(result.stdout)
        self.assertEqual(report["action"]["packets"], 2)
        self.assertEqual(report["action"]["redacted"], 1)
        self.assertEqual(report["action"]["truncated"], 1)
        self.assertEqual(report["action"]["timeline"][1]["offset_ms"], 15)
        self.assertEqual(report["diagnostics"][0]["within_packet_window"], 1)
        self.assertEqual(report["diagnostics"][0]["sequence_gaps"], 1)

    def test_incomplete_capture_returns_partial_report(self):
        capture = self.write_jsonl("incomplete", [dict(event="start")])
        with capture.open("a") as file:
            file.write('{"event":')
        result = self.run_report(capture)
        self.assertEqual(result.returncode, 2)
        action = json.loads(result.stdout)["action"]
        self.assertEqual(action["status"], "incomplete")
        self.assertEqual(action["malformed"], 1)

    def test_invalid_types_do_not_crash_and_unknown_stream_does_not_leak(self):
        base = dict(event="packet", unix_ms=1, opcode=4, body_len=0, direction="C2S")
        capture = self.write_jsonl("capture", [
            dict(event="start"), dict(base, stream=[]), dict(base, stream="SENSITIVE_NAME"),
            dict(event="stop"),
        ])
        result = self.run_report(capture, "--timeline", "0")
        self.assertEqual(result.returncode, 2)
        action = json.loads(result.stdout)["action"]
        self.assertEqual(action["top_packets"][0]["stream"], "other")
        self.assertEqual(action["timeline_omitted"], 1)
        self.assertNotIn("SENSITIVE_NAME", result.stdout)

    def test_timeline_keeps_earliest_packets_in_timestamp_order(self):
        def packet(stamp, opcode):
            return dict(event="packet", stream="world", direction="S2C",
                        unix_ms=stamp, opcode=opcode, body_len=0)

        capture = self.write_jsonl("capture", [
            dict(event="start"), packet(105, 1), packet(100, 2),
            packet(90, 3), packet(90, 4), dict(event="stop"),
        ])
        result = self.run_report(capture, "--timeline", "3")
        self.assertEqual(result.returncode, 0, result.stderr)
        action = json.loads(result.stdout)["action"]
        self.assertEqual([(r["offset_ms"], r["opcode"]) for r in action["timeline"]],
                         [(0, 3), (0, 4), (10, 2)])
        self.assertEqual(action["timeline_omitted"], 1)

    def test_interleaved_runs_do_not_hide_or_double_count_sequence_gaps(self):
        capture = self.write_jsonl("capture", [dict(event="start"), dict(event="stop")])
        diagnostics = self.write_jsonl("diagnostics", [
            dict(format_version=1, unix_ms=100, sequence=seq, run_id=run)
            for run, seq in [("PRIVATE_A", 1), ("PRIVATE_B", 1), ("PRIVATE_A", 3),
                             ("PRIVATE_A", 2), ("PRIVATE_A", 4), ("PRIVATE_B", 2)]
        ])
        result = self.run_report(capture, "--diagnostic", str(diagnostics))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("PRIVATE", result.stdout)
        diagnostic = json.loads(result.stdout)["diagnostics"][0]
        self.assertEqual(diagnostic["sequence_gaps"], 1)
        self.assertEqual(diagnostic["sequence_restarts"], 1)

    def test_missing_input_does_not_print_path(self):
        result = self.run_report(self.root / "SECRET_FILE")
        self.assertEqual(result.returncode, 1)
        self.assertNotIn("SECRET_FILE", result.stderr)
