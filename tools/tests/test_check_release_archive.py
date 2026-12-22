"""Synthetic-only tests for the release package validator."""

import importlib.util
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch
import warnings
import zipfile


SCRIPT = Path(__file__).resolve().parents[1] / "check_release_archive.py"
SPEC = importlib.util.spec_from_file_location("check_release_archive", SCRIPT)
validator = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(validator)
REVISION = "1234567890abcdef" * 2 + "12345678"
OTHER_REVISION = "f" * 40
FIXTURE_CONTENT = b"Synthetic release fixture: "


class ReleaseArchiveTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.source = self.root / "trusted"
        self.package = self.root / "package"
        self.source.mkdir()
        self.package.mkdir()
        self.files = {name: FIXTURE_CONTENT + name.encode() for name in validator.SOURCE_PATHS}
        self.files[validator.REVISION] = REVISION.encode() + b"\n"
        for name, content in self.files.items():
            (self.package / name).write_bytes(content)
            if name != validator.REVISION:
                source_file = self.source / validator.SOURCE_PATHS[name]
                source_file.parent.mkdir(parents=True, exist_ok=True)
                source_file.write_bytes(content)

    def make_zip(self, prefix="", *, wrapper=False, extra=None, duplicate=None):
        out = self.root / "release.zip"
        with warnings.catch_warnings():
            warnings.simplefilter("ignore", UserWarning)  # duplicate fixture is intentional
            with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as archive:
                if wrapper:
                    archive.writestr(prefix, b"")
                for name, contents in self.files.items():
                    archive.writestr(prefix + name, contents)
                if extra:
                    archive.writestr(*extra)
                if duplicate:
                    archive.writestr(prefix + duplicate, self.files[duplicate])
        return out

    def check(self, path, *, source_root=None, revision=REVISION):
        validator.validate_package(path, revision, source_root)

    def test_valid_directory_and_trusted_source(self):
        self.check(self.package)
        self.check(self.package, source_root=self.source)

    def test_valid_flat_and_wrapped_archives_are_not_extracted(self):
        for prefix, wrapper in (("", False), ("package/", True), ("package/", False)):
            with self.subTest(prefix=prefix, wrapper=wrapper):
                archive = self.make_zip(prefix, wrapper=wrapper)
                before = set(self.root.iterdir())
                self.check(archive, source_root=self.source)
                self.assertEqual(before, set(self.root.iterdir()))

    def test_windows_line_endings_and_optional_utf8_bom(self):
        (self.package / validator.REVISION).write_bytes(b"\xef\xbb\xbf" + REVISION.upper().encode() + b"\r\n")
        self.check(self.package)

    def test_revision_mismatch_malformed_or_extra_lines(self):
        for body in (OTHER_REVISION.encode(), b"123", REVISION.encode() + b"\nother\n"):
            with self.subTest(body=body):
                (self.package / validator.REVISION).write_bytes(body)
                with self.assertRaisesRegex(validator.InvalidPackage, "revision"):
                    self.check(self.package)
        with self.assertRaisesRegex(validator.InvalidPackage, "expected revision"):
            self.check(self.package, revision="abc")

    def test_unexpected_directory_member_not_echoed(self):
        unexpected = "synthetic-private-filename.txt"
        (self.package / unexpected).write_bytes(b"FAKE-SENSITIVE-CONTENT")
        result = subprocess.run(
            [sys.executable, str(SCRIPT), str(self.package), "--expected-revision", REVISION],
            capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("unexpected entries", result.stderr)
        self.assertNotIn(unexpected, result.stderr)
        self.assertNotIn("FAKE-SENSITIVE-CONTENT", result.stderr)

    def test_missing_empty_and_non_regular_members(self):
        fixture = self.package / "WINDOWS.md"
        fixture.unlink()
        with self.assertRaisesRegex(validator.InvalidPackage, "missing"):
            self.check(self.package)
        fixture.touch()
        with self.assertRaisesRegex(validator.InvalidPackage, "empty"):
            self.check(self.package)
        fixture.unlink()
        fixture.mkdir()
        with self.assertRaisesRegex(validator.InvalidPackage, "non-regular"):
            self.check(self.package)

    def test_directory_symlink_is_not_followed(self):
        fixture = self.package / "WINDOWS.md"
        fixture.unlink()
        source = self.source / validator.SOURCE_PATHS["WINDOWS.md"]
        try:
            fixture.symlink_to(source)
        except (OSError, NotImplementedError):
            self.skipTest("file symlinks unavailable")
        with self.assertRaisesRegex(validator.InvalidPackage, "non-regular"):
            self.check(self.package)

    def test_trusted_source_byte_mismatch(self):
        fixture = self.package / "config.example.toml"
        data = fixture.read_bytes()
        fixture.write_bytes(b"x" + data[1:])
        with self.assertRaisesRegex(validator.InvalidPackage, "differs from its trusted"):
            self.check(self.package, source_root=self.source)
        self.files["config.example.toml"] = fixture.read_bytes()
        with self.assertRaisesRegex(validator.InvalidPackage, "differs from its trusted"):
            self.check(self.make_zip(), source_root=self.source)

    def test_source_root_path_symlink_is_rejected(self):
        source = self.source / validator.SOURCE_PATHS["WINDOWS.md"]
        source.unlink()
        try:
            source.symlink_to(self.package / "WINDOWS.md")
        except (OSError, NotImplementedError):
            self.skipTest("file symlinks unavailable")
        with self.assertRaisesRegex(validator.InvalidPackage, "symbolic link"):
            self.check(self.package, source_root=self.source)

    def test_archive_unexpected_paths_and_mixed_prefixes(self):
        for path in ("../private", "/private", "nested/private", "package\\private", "WOWCTL.EXE"):
            with self.subTest(path=path):
                with self.assertRaises(validator.InvalidPackage):
                    self.check(self.make_zip(extra=(path, b"synthetic")))
        with self.assertRaises(validator.InvalidPackage):
            self.check(self.make_zip(prefix="package/", extra=("private.txt", b"synthetic")))

    def test_archive_duplicate_and_missing_names(self):
        with self.assertRaisesRegex(validator.InvalidPackage, "duplicate"):
            self.check(self.make_zip(duplicate="WINDOWS.md"))
        del self.files["WINDOWS.md"]
        with self.assertRaisesRegex(validator.InvalidPackage, "missing"):
            self.check(self.make_zip())

    def test_archive_symlink_and_directory_entries_rejected(self):
        del self.files["WINDOWS.md"]
        link = zipfile.ZipInfo("WINDOWS.md")
        link.create_system = 3
        link.external_attr = (stat.S_IFLNK | 0o777) << 16
        with self.assertRaisesRegex(validator.InvalidPackage, "non-regular"):
            self.check(self.make_zip(extra=(link, b"synthetic link target")))
        directory = zipfile.ZipInfo("WINDOWS.md")
        directory.create_system = 3
        directory.external_attr = (stat.S_IFDIR | 0o755) << 16
        with self.assertRaisesRegex(validator.InvalidPackage, "non-regular"):
            self.check(self.make_zip(extra=(directory, b"")))

    def test_archive_crc_mismatch_and_malformed_zip(self):
        archive = self.root / "release.zip"
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_STORED) as zip_file:
            for name, content in self.files.items():
                zip_file.writestr(name, content)
        data = archive.read_bytes()
        original = self.files["wowctl.exe"]
        archive.write_bytes(data.replace(original, b"x" + original[1:], 1))
        with self.assertRaisesRegex(validator.InvalidPackage, "integrity"):
            self.check(archive)
        archive.write_bytes(b"not a zip")
        with self.assertRaisesRegex(validator.InvalidPackage, "integrity"):
            self.check(archive)

    def test_size_limit(self):
        with patch.object(validator, "MAX_FILE_BYTES", 64):
            (self.package / "WINDOWS.md").write_bytes(b"x" * 65)
            with self.assertRaisesRegex(validator.InvalidPackage, "oversized"):
                self.check(self.package)
            self.files["WINDOWS.md"] = b"x" * 65
            with self.assertRaisesRegex(validator.InvalidPackage, "oversized"):
                self.check(self.make_zip())

    def test_cli_list_source_paths_and_validate(self):
        listed = subprocess.run([sys.executable, str(SCRIPT), "--list-source-paths"],
                                text=True, capture_output=True, check=True)
        self.assertEqual(listed.stdout.splitlines(), list(validator.SOURCE_FILES))
        self.assertEqual({Path(path).name for path in listed.stdout.splitlines()} | {validator.REVISION}, validator.ALLOWED)
        result = subprocess.run(
            [sys.executable, str(SCRIPT), str(self.package), "--expected-revision", REVISION,
             "--source-root", str(self.source)], capture_output=True, text=True, check=True,
        )
        self.assertIn("matches trusted source/build bytes", result.stdout)


if __name__ == "__main__":
    unittest.main()
