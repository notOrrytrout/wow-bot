from copy import deepcopy
import json
import os
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from restoration_matrix_summary import MatrixError, derived_summary, load_matrix, reconcile, summary_matches


def fixture():
    return {"schema_version": 1, "behaviors": [
        {"id": 1, "disposition": "partial", "status": "unchanged label"},
        {"id": 2, "disposition": "restored", "status": "unchanged label"},
        {"id": 3, "disposition": "partial", "status": "unchanged label"},
    ], "summary": {"restored": 3}, "other": {"preserve": True}}


class MatrixSummaryTests(unittest.TestCase):
    def test_derived_from_disposition_not_secondary_status(self):
        self.assertEqual({"partial": 2, "restored": 1}, derived_summary(fixture()))
        self.assertFalse(summary_matches(fixture()))

    def test_bool_is_not_a_count(self):
        data = fixture()
        data["summary"] = {"partial": 2, "restored": True}
        self.assertFalse(summary_matches(data))

    def test_duplicate_or_missing_id_and_missing_disposition_rejected(self):
        for alteration in (lambda x: x["behaviors"][1].update(id=1),
                           lambda x: x["behaviors"][1].pop("id"),
                           lambda x: x["behaviors"][1].pop("disposition")):
            data = fixture(); alteration(data)
            with self.assertRaises(MatrixError):
                derived_summary(data)

    def test_reconcile_preserves_rows_all_other_contents_and_is_idempotent(self):
        data = fixture()
        with tempfile.TemporaryDirectory(dir=os.environ.get("WOW_MATRIX_TEST_ROOT")) as directory:
            path = Path(directory) / "matrix.json"
            path.write_text(json.dumps(data), encoding="utf-8")
            self.assertTrue(reconcile(path))
            expected = deepcopy(data); expected["summary"] = derived_summary(data)
            self.assertEqual(expected, load_matrix(path))
            before = path.read_bytes()
            self.assertFalse(reconcile(path))
            self.assertEqual(before, path.read_bytes())
            path.write_text('{"schema_version":1,"schema_version":1}', encoding="utf-8")
            invalid = path.read_bytes()
            with self.assertRaises(MatrixError):
                reconcile(path)
            self.assertEqual(invalid, path.read_bytes())


if __name__ == "__main__":
    unittest.main()
