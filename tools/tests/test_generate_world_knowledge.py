import json
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_world_knowledge import git_commit, gear_stock_hints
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

    def test_low_level_vendor_stock_hints_match_native_contract(self):
        with TemporaryDirectory() as directory:
            root = Path(directory)
            def sql(name, columns, values):
                definition = ",\n".join(f"  `{column}` int NOT NULL" for column in columns.split())
                (root / f"{name}.sql").write_text(f"CREATE TABLE `{name}` (\n{definition}\n) ENGINE=InnoDB;\nINSERT INTO `{name}` VALUES\n{values};\n")
            sql("item_template", "entry class subclass InventoryType AllowableClass RequiredLevel BuyPrice BuyCount",
                "(100,4,1,5,-1,1,40,1),(101,4,3,5,3,1,70,1),(102,2,10,17,-1,9,90,1),(103,4,2,5,-1,10,100,1),(104,0,0,0,-1,1,5,5)")
            self.assertEqual(gear_stock_hints(root), {})
            sql("npc_vendor", "entry item ExtendedCost", "(10,102,8),(10,101,0),(10,100,0),(10,103,0),(11,104,0),(12,100,0),(12,-55,0),(13,9999,0)")
            self.assertEqual(gear_stock_hints(root), {
                10: [dict(item_id=100, item_class=4, subclass=1, inventory_type=5, allowable_class=0xFFFFFFFF, required_level=1, price_copper=40, buy_count=1, extended_cost=0),
                     dict(item_id=101, item_class=4, subclass=3, inventory_type=5, allowable_class=3, required_level=1, price_copper=70, buy_count=1, extended_cost=0),
                     dict(item_id=102, item_class=2, subclass=10, inventory_type=17, allowable_class=0xFFFFFFFF, required_level=9, price_copper=90, buy_count=1, extended_cost=8)],
                11: [],
            })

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
