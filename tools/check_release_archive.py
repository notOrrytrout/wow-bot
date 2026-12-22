#!/usr/bin/env python3
"""Validate the shareable Windows release package, without extracting it.

This checks the exact release allowlist and revision, not whether arbitrary
contents (including executables) are safe or free of secrets. Use a trusted
build/source root for byte-for-byte packaging checks before publishing.
"""

import argparse
import hashlib
from pathlib import Path
import re
import stat
import struct
import sys
import zipfile
import zlib


# The packaging workflow can use --list-source-paths, making the source and
# release allowlists a single source of truth.
SOURCE_FILES = (
    "target/release/wowctl.exe",
    "target/release/wow-bot-supervisor.exe",
    "target/release/wow-bot-worker.exe",
    "config.example.toml",
    "bots.example.toml",
    "docs/WINDOWS.md",
)
SOURCE_PATHS = {Path(path).name: path for path in SOURCE_FILES}
REVISION = "REVISION.txt"
ALLOWED = frozenset(SOURCE_PATHS) | {REVISION}
if len(SOURCE_PATHS) != len(SOURCE_FILES) or REVISION in SOURCE_PATHS:
    raise RuntimeError("release source paths must have unique package filenames")
MAX_FILE_BYTES = 512 * 1024 * 1024
MAX_TOTAL_BYTES = 2 * 1024 * 1024 * 1024
MAX_REVISION_BYTES = 128
CHUNK_SIZE = 1024 * 1024
SHA_RE = re.compile(r"[0-9a-fA-F]{40}")


class InvalidPackage(ValueError):
    """An artifact failed a check; messages must not reveal unexpected names."""


def _check_names(names):
    if len(names) != len(set(names)):
        raise InvalidPackage("package contains duplicate file names")
    if set(names) - ALLOWED:
        # An unexpected filename might itself contain private information.
        raise InvalidPackage("package contains unexpected entries")
    if ALLOWED - set(names):
        raise InvalidPackage("package is missing required entries")


def _check_sizes(sizes):
    if any(size <= 0 or size > MAX_FILE_BYTES for size in sizes.values()):
        raise InvalidPackage("package contains an empty or oversized file")
    if sizes[REVISION] > MAX_REVISION_BYTES:
        raise InvalidPackage("package revision file is oversized")
    if sum(sizes.values()) > MAX_TOTAL_BYTES:
        raise InvalidPackage("package exceeds the size limit")


def _digest(stream, expected_size):
    digest = hashlib.sha256()
    counted = 0
    while chunk := stream.read(CHUNK_SIZE):
        counted += len(chunk)
        if counted > expected_size:
            raise InvalidPackage("package file size changed during validation")
        digest.update(chunk)
    if counted != expected_size:
        raise InvalidPackage("package file size changed during validation")
    return digest.digest()


def _check_revision(data, expected_revision):
    try:
        text = data.decode("utf-8-sig")
    except UnicodeDecodeError:
        raise InvalidPackage("package revision is not a valid commit ID") from None
    if text.endswith("\r\n"):
        text = text[:-2]
    elif text.endswith("\n"):
        text = text[:-1]
    if not SHA_RE.fullmatch(text) or text.lower() != expected_revision.lower():
        raise InvalidPackage("package revision does not match the expected commit")


def _regular_file_size(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode):
        raise InvalidPackage("package contains a non-regular file")
    return info.st_size


def _check_source_digest(source_root, name, size, actual_digest):
    if source_root is None or name == REVISION:
        return
    source = source_root
    for part in Path(SOURCE_PATHS[name]).parts:
        source /= part
        if source.is_symlink():
            raise InvalidPackage("trusted source/build path contains a symbolic link")
    if _regular_file_size(source) != size:
        raise InvalidPackage("packaged file differs from its trusted source/build file")
    with source.open("rb") as stream:
        if _digest(stream, size) != actual_digest:
            raise InvalidPackage("packaged file differs from its trusted source/build file")


def _validate_stream(stream, name, size, expected_revision, source_root):
    if name == REVISION:
        data = stream.read(MAX_REVISION_BYTES + 1)
        if len(data) != size:
            raise InvalidPackage("package revision file size is invalid")
        _check_revision(data, expected_revision)
    else:
        digest = _digest(stream, size)
        _check_source_digest(source_root, name, size, digest)


def _validate_directory(package, expected_revision, source_root):
    entries = {entry.name: entry for entry in package.iterdir()}
    _check_names(list(entries))
    sizes = {name: _regular_file_size(path) for name, path in entries.items()}
    _check_sizes(sizes)
    for name, path in sorted(entries.items()):
        with path.open("rb") as stream:
            _validate_stream(stream, name, sizes[name], expected_revision, source_root)


def _check_zip_type(info, *, directory=False):
    # ZIP stores Unix mode bits in the upper word, sometimes as zero/permissions
    # only, and DOS directory/reparse flags in the lower word.
    kind = stat.S_IFMT(info.external_attr >> 16)
    dos_directory = bool(info.external_attr & 0x10)
    dos_reparse_point = bool(info.external_attr & 0x400)
    if dos_reparse_point or info.flag_bits & 0x1:
        raise InvalidPackage("archive contains a link or encrypted entry")
    if info.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
        raise InvalidPackage("archive contains an unsupported compression format")
    if directory:
        if not info.is_dir() or kind not in (0, stat.S_IFDIR) or info.file_size:
            raise InvalidPackage("archive contains an invalid wrapper directory")
    elif info.is_dir() or dos_directory or kind not in (0, stat.S_IFREG):
        raise InvalidPackage("archive contains a non-regular file")


def _validate_zip(package, expected_revision, source_root):
    with zipfile.ZipFile(package) as archive:
        infos = archive.infolist()
        if len(infos) != len({info.orig_filename for info in infos}):
            raise InvalidPackage("archive contains duplicate file names")
        # Exact flat layout or the single literal package/ prefix. Do not extract
        # or normalize untrusted names; reject everything else (including paths
        # with traversal, backslashes, absolute paths or NUL truncation).
        if any(info.filename != info.orig_filename for info in infos):
            raise InvalidPackage("archive contains an invalid entry name")
        prefix = "package/" if any(info.filename.startswith("package/") for info in infos) else ""
        entries = {}
        for info in infos:
            if prefix and info.filename == prefix:
                _check_zip_type(info, directory=True)
                continue
            if not info.filename.startswith(prefix):
                raise InvalidPackage("archive contains unexpected entries")
            name = info.filename[len(prefix):]
            entries[name] = info
        _check_names(list(entries))
        for info in entries.values():
            _check_zip_type(info)
        sizes = {name: info.file_size for name, info in entries.items()}
        _check_sizes(sizes)
        # Streaming reads through EOF verify CRCs. Only allowlisted members have
        # their contents read, and no contents or unexpected names are printed.
        for name, info in sorted(entries.items()):
            with archive.open(info) as stream:
                _validate_stream(stream, name, sizes[name], expected_revision, source_root)


def validate_package(package, expected_revision, source_root=None):
    """Validate a staged directory or ZIP; optionally compare trusted input bytes."""
    if not SHA_RE.fullmatch(expected_revision):
        raise InvalidPackage("expected revision must be a full 40-digit Git commit ID")
    package = Path(package)
    source_root = Path(source_root) if source_root is not None else None
    try:
        if source_root is not None and (source_root.is_symlink() or not source_root.is_dir()):
            raise InvalidPackage("trusted source/build root is not a regular directory")
        mode = package.lstat().st_mode
        if stat.S_ISDIR(mode):
            _validate_directory(package, expected_revision, source_root)
        elif stat.S_ISREG(mode) and package.suffix.lower() == ".zip":
            _validate_zip(package, expected_revision, source_root)
        else:
            raise InvalidPackage("package must be a regular directory or ZIP archive")
    except (OSError, zipfile.BadZipFile, RuntimeError, EOFError, UnicodeError, struct.error, zlib.error):
        # Do not print exception messages: malformed input can include private
        # names or contents. Do not read unrecognized entries.
        raise InvalidPackage("package or trusted input could not be read or passed integrity checks") from None


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("package", nargs="?", type=Path, help="release package directory or ZIP archive")
    parser.add_argument("--expected-revision", help="trusted full Git commit ID")
    parser.add_argument("--source-root", type=Path, help="trusted checkout/build root; compare all packaged source/build bytes")
    parser.add_argument("--list-source-paths", action="store_true", help="print release input paths for packaging instead of validating")
    args = parser.parse_args(argv)
    if args.list_source_paths:
        if args.package is not None or args.expected_revision is not None or args.source_root is not None:
            parser.error("--list-source-paths cannot be combined with validation arguments")
        print(*SOURCE_FILES, sep="\n")
        return 0
    if args.package is None or args.expected_revision is None:
        parser.error("package and --expected-revision are required for validation")
    try:
        validate_package(args.package, args.expected_revision, args.source_root)
    except InvalidPackage as exc:
        print(f"Release package rejected: {exc}", file=sys.stderr)
        return 1
    print("Release package passed allowlist, file-type and revision checks" +
          (" and matches trusted source/build bytes." if args.source_root else "."))
    return 0


if __name__ == "__main__":
    sys.exit(main())
