# Offline asset content identity

The normal runtime-assets manifest is a quick inventory of configured directories,
file counts, and modification times. These are **not** proof of equal content.
The default generation path remains metadata-only, including at startup.
Map IDs in the inventory are recognized from canonical asset filenames,
including IDs wider than three digits, instead of treating every
digit-prefixed filename as a map file. Terrain, MMAP and VMAP caches check
file metadata for refresh; VMAP also checks supported model dependencies and
clears stale evidence when a tile disappears. Size and modification time are
not an atomic multi-file snapshot. Regenerate assets while services are
quiescent rather than editing them during navigation.

For an explicit offline comparison of trusted, quiescent inputs, use the existing
asset-manifest generator's opt-in flag:

```sh
world-knowledge-gen assets --config PATH --content-identity OUTPUT
```

Choose an output outside the immediate contents of all four source directories.
The optional `sources.<directory>.content_sha256` fields identify the immediate
regular files by sorted UTF-8 file name and exact contents. The hash uses the
`wow-runtime-asset-directory-v1` domain marker followed by NUL, then big-endian
64-bit file count and, for each file, name byte length, name bytes, content
length and content bytes. Absolute paths, timestamps, directory entry order,
and nested directories are not hashed. Symlink entries and special files are
rejected rather than silently followed. The operation reads the full file
contents in bounded chunks and can take time on large inputs.

Version-1 manifests without these fields remain readable. A missing field means
content identity was not calculated. Compare the four corresponding digest
fields, not the complete JSON (which still contains location and time metadata).
This is a reproducibility check, not a signature, atomic snapshot, or attestation
of authenticity. Keep manifests containing local paths private.
