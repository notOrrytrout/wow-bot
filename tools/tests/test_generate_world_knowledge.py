import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_world_knowledge import git_commit
from generate_world_knowledge import write_catalog


class CatalogPublicationTests(unittest.TestCase):
    def test_does_not_overwrite_a_fixed_temp_file_or_publish_invalid_json(self):
        with TemporaryDirectory() as directory:
            output = Path(directory) / "catalog.json"
            stale = output.with_suffix(".json.tmp")
            stale.write_text("other output", encoding="utf-8")
            write_catalog(output, {"world": "sélect"})
            with self.assertRaises(ValueError):
                write_catalog(output, {"world": float("nan")})
            self.assertEqual(json.loads(output.read_text()), {"world": "sélect"})
            self.assertEqual(stale.read_text(), "other output")
            self.assertCountEqual(output.parent.iterdir(), [output, stale])

    def test_source_snapshot_does_not_take_revision_from_enclosing_repository(self):
        with TemporaryDirectory() as directory, patch("build_world_knowledge.subprocess.check_output") as git:
            root = Path(directory)
            self.assertIsNone(git_commit(root))
            git.assert_not_called()
            root.joinpath(".git").write_text("gitdir: worktree", encoding="utf-8")
            git.return_value = "worktree-commit\n"
            self.assertEqual(git_commit(root), "worktree-commit")


if __name__ == "__main__":
    unittest.main()
