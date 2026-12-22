"""Synthetic tests only; no repository, external data or process is accessed."""
from copy import deepcopy
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from validation_evidence import EvidenceError, canonical_json, load_report, record_report, validate_report


COMMIT = "a" * 40


def example():
    return {
        "schema_version": 1,
        "revision": {"commit": COMMIT, "worktree": "clean"},
        "context": {"platform": "macos", "architecture": "aarch64",
                    "dependency_lock": {"kind": "not-applicable", "digest": None}},
        "checks": [
            {"id": "unit", "status": "passed", "fixture": "not-required",
             "mode": "test", "profile": "test",
             "counts": {"passed": 4, "failed": 0, "skipped": 1}, "note": ""},
            {"id": "fixture", "status": "skipped", "fixture": "unavailable",
             "mode": "test", "profile": "test",
             "counts": None, "note": "Fixture not present"},
            {"id": "format", "status": "not-run", "fixture": "not-required",
             "mode": "format", "profile": "not-applicable",
             "counts": None, "note": "Outside this review"},
        ],
    }


class EvidenceTests(unittest.TestCase):
    def test_cancelled_result_requires_version_two_and_explanation(self):
        report = example()
        report["checks"][0].update(status="cancelled", note="Stopped after execution began")
        with self.assertRaises(EvidenceError):
            validate_report(report)
        report["schema_version"] = 2
        result = validate_report(report)
        self.assertEqual(result["schema_version"], 2)
        self.assertEqual(result["checks"][-1]["status"], "cancelled")
        report["checks"][0]["note"] = " "
        with self.assertRaises(EvidenceError):
            validate_report(report)

    def test_cancelled_counts_are_optional_and_version_one_is_preserved(self):
        old = example()
        self.assertEqual(validate_report(old)["schema_version"], 1)
        report = example()
        report["schema_version"] = 2
        report["checks"][0].update(status="cancelled", counts=None, note="Cancelled after start; counts unknown")
        self.assertIsNone(validate_report(report)["checks"][-1]["counts"])
        report["checks"][0]["counts"] = {"passed": 2, "failed": 0, "skipped": 0}
        self.assertEqual(validate_report(report)["checks"][-1]["counts"]["passed"], 2)
        report["schema_version"] = 3
        with self.assertRaises(EvidenceError):
            validate_report(report)

    def test_canonical_order_and_repeatability(self):
        report = example()
        reordered = deepcopy(report)
        reordered["checks"].reverse()
        self.assertEqual(canonical_json(report), canonical_json(reordered))
        self.assertEqual(["fixture", "format", "unit"],
                         [check["id"] for check in validate_report(report)["checks"]])

    def test_exact_revision_matches_only_full_commit(self):
        self.assertEqual(COMMIT, validate_report(example(), expected_commit=COMMIT)["revision"]["commit"])
        with self.assertRaises(EvidenceError):
            validate_report(example(), expected_commit="b" * 40)
        report = example()
        report["revision"]["commit"] = "a" * 7
        with self.assertRaises(EvidenceError):
            validate_report(report)

    def test_dirty_and_unknown_cannot_claim_exact_tree(self):
        for worktree in ("dirty", "unknown"):
            report = example()
            report["revision"]["worktree"] = worktree
            self.assertEqual(worktree, validate_report(report)["revision"]["worktree"])
            with self.assertRaises(EvidenceError):
                validate_report(report, require_clean=True)

    def test_pass_requires_fixture_when_necessary(self):
        for state in ("unavailable", "unknown"):
            report = example()
            report["checks"][0]["fixture"] = state
            with self.assertRaises(EvidenceError):
                validate_report(report)
        report["checks"][0]["fixture"] = "available"
        validate_report(report)

    def test_no_execution_counts_for_skips_or_not_run(self):
        for index in (1, 2):
            report = example()
            report["checks"][index]["counts"] = {"passed": 0, "failed": 0, "skipped": 1}
            with self.assertRaises(EvidenceError):
                validate_report(report)

    def test_skip_and_not_run_need_explanation(self):
        for index in (1, 2):
            report = example()
            report["checks"][index]["note"] = " "
            with self.assertRaises(EvidenceError):
                validate_report(report)

    def test_pass_cannot_hide_failure_or_all_skipped(self):
        for counts in ({"passed": 4, "failed": 1, "skipped": 0},
                       {"passed": 0, "failed": 0, "skipped": 4}):
            report = example()
            report["checks"][0]["counts"] = counts
            with self.assertRaises(EvidenceError):
                validate_report(report)

    def test_failed_result_and_non_test_checks_can_have_no_counts(self):
        for status in ("passed", "failed"):
            report = example()
            report["checks"][0].update(status=status, counts=None)
            validate_report(report)

    def test_duplicate_check_unknown_field_and_boolean_counts_rejected(self):
        report = example()
        report["checks"].append(deepcopy(report["checks"][0]))
        with self.assertRaises(EvidenceError):
            validate_report(report)
        report = example()
        report["unexpected"] = True
        with self.assertRaises(EvidenceError):
            validate_report(report)
        report = example()
        report["checks"][0]["counts"]["passed"] = True
        with self.assertRaises(EvidenceError):
            validate_report(report)

    def test_neutral_platform_architecture_mode_and_profile(self):
        report = example()
        self.assertEqual("macos", validate_report(report)["context"]["platform"])
        for field, value in (("platform", "/private/host"), ("architecture", "private-machine")):
            invalid = deepcopy(report)
            invalid["context"][field] = value
            with self.assertRaises(EvidenceError):
                validate_report(invalid)
        for field in ("mode", "profile"):
            invalid = deepcopy(report)
            invalid["checks"][0][field] = "private/custom"
            with self.assertRaises(EvidenceError):
                validate_report(invalid)

    def test_dependency_lock_sha256_or_explicit_non_applicability(self):
        report = example()
        report["context"]["dependency_lock"] = {"kind": "sha256", "digest": "b" * 64}
        self.assertEqual("b" * 64, validate_report(report)["context"]["dependency_lock"]["digest"])
        for kind, digest in (("sha256", None), ("sha256", "not-a-digest"),
                             ("unknown", "b" * 64), ("not-applicable", "b" * 64)):
            invalid = deepcopy(report)
            invalid["context"]["dependency_lock"] = {"kind": kind, "digest": digest}
            with self.assertRaises(EvidenceError):
                validate_report(invalid)
        report["context"]["dependency_lock"] = {"kind": "unknown", "digest": None}
        validate_report(report)

    def test_recorder_uses_canonical_output_and_invalid_input_preserves_prior_file(self):
        with tempfile.TemporaryDirectory() as directory:
            source = Path(directory) / "source.json"
            output = Path(directory) / "output.json"
            source.write_text(json.dumps(example()))
            record_report(source, output, expected_commit=COMMIT, require_clean=True)
            original = output.read_bytes()
            self.assertEqual(original, canonical_json(example()).encode())
            source.write_text('{"schema_version": 1, "schema_version": 1}')
            with self.assertRaises(EvidenceError):
                record_report(source, output)
            self.assertEqual(original, output.read_bytes())
            self.assertEqual({source, output}, set(Path(directory).iterdir()))
            self.assertEqual(COMMIT, load_report(output)["revision"]["commit"])


if __name__ == "__main__":
    unittest.main()
