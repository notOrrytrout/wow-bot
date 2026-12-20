from pathlib import Path
import sys
from tempfile import TemporaryDirectory
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from build_world_knowledge import rows
from generate_transport_catalog import create_manifest, insert_rows


class SqlDumpTests(unittest.TestCase):
    def test_reads_extended_inline_and_multiline_inserts(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "fixture.sql"
            path.write_text(
                "INSERT INTO `example` VALUES (1,'NULL',NULL), (2,' a,b;()  ','');\n"
                "  insert into `example` values\n"
                "(3,'it''s fine','line\\nnext'),\n"
                "(4,'one\ntwo',' a ');\n",
                encoding="utf-8",
            )
            self.assertEqual(list(rows(path)), [
                ["1", "NULL", None], ["2", " a,b;()  ", ""],
                ["3", "it's fine", "line\nnext"], ["4", "one\ntwo", " a "],
            ])

    def test_transport_names_with_punctuation_do_not_truncate_the_dump(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "transports.sql"
            path.write_text(
                "INSERT INTO other VALUES (0,0,'ignore');\n"
                "INSERT INTO transports VALUES (1,11,'Ship; (North)'),(2,12,'Ship South');",
                encoding="utf-8",
            )
            manifest, gaps = create_manifest(insert_rows(path, "transports"), [], [])
            self.assertEqual(gaps, [11, 12])
            self.assertEqual([route["name"] for route in manifest["transports"]], [
                "Ship; (North)", "Ship South",
            ])

    def test_explicit_column_order_is_normalized_for_world_dump(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "example.sql"
            path.write_text(
                "CREATE TABLE `example` (\n  `id` int,\n  `name` text\n) ENGINE=InnoDB;\n"
                "INSERT INTO `example` (`Name`, `id`) VALUES ('name', 7);",
                encoding="utf-8",
            )
            self.assertEqual(list(rows(path)), [["7", "name"]])
            with self.assertRaisesRegex(ValueError, "required INSERT columns"):
                list(insert_rows(path, columns=("id", "missing")))

    def test_missing_statement_terminator_fails_instead_of_returning_partial_results(self):
        with TemporaryDirectory() as directory:
            path = Path(directory) / "broken.sql"
            path.write_text("INSERT INTO example VALUES (1,'a'),(2,'unfinished", encoding="utf-8")
            with self.assertRaisesRegex(ValueError, "truncated INSERT"):
                list(insert_rows(path))


if __name__ == "__main__":
    unittest.main()
