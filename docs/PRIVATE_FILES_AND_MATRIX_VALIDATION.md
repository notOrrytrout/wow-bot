# Private-file protection and restoration-matrix consistency

## Private-file protection: conservative platform boundary

The private-file specification requires reliable owner-restricted access. Main's
shared `crates/wow-infra/src/security/paths.rs` helpers now expose a single
fail-closed support gate for operations that require verified private-file
semantics. Unix helpers create private files and directories with restricted
creation modes and reject unexpected metadata errors, symbolic links, and wrong
path types rather than ignoring them. Existing protected helper calls remain
unsupported on Windows; no new bypass or claim of Windows ACL support is added.

The legacy Windows ACL approach was reviewed as a reference, not imported.
Successful ACL tool execution alone does not establish effective owner-only
access, handle-bound identity or that existing restrictions are preserved. A
vetted native backend and native Windows acceptance fixtures are still required.
The macOS development host cannot establish those properties. Existing Windows
setup and public/offline configuration workflows are deliberately left unchanged
rather than silently disabled. Their presence is not proof of private-file ACL
parity; legacy call-site privacy requires separate review. New protected-record
operations must use the fail-closed helper, not an unchecked fallback.

Windows filesystem prefixes are syntax, not independent filesystem objects.
The protected-path walker checks the actual rooted components, rejects
ambiguous drive-relative prefixes, and continues to propagate unexpected
metadata errors. A native synthetic regression covers canonical verbatim paths;
this is separate from ACL enforcement.

The shared `inspect_private_regular_file` helper rejects non-regular, linked,
and group/other-accessible files without changing their mode or creating a file.
`secure_private_file` uses the same regular-file/link contract before permission
changes; review-record reads use the same inspection helper. The tests verify
linked synthetic targets keep their mode and bytes unchanged. These are metadata
guards for trusted local paths, not a concurrent filesystem security boundary.

Use synthetic files only for `security::paths::tests`. The tests verify the
unsupported branch and restrictive Unix modes/wrong path type; the native
non-Unix test verifies rejection before a target is created. This is not proof
of ACL enforcement, ownership or race-free handling on every filesystem. See
[private data security spec](../openspec/specs/private-data-security/spec.md)
and [traceability](TRACEABILITY.md) for outstanding acceptance criteria.

## Restoration matrix summary

The existing [`RESTORATION_MATRIX.json`](RESTORATION_MATRIX.json) is the sole
source of truth for each behavior row's `disposition`. The top-level `summary`
is a derived count, not an independent set of capability ratings. The utility
`tools/restoration_matrix_summary.py` computes the aggregate directly from those
rows and never judges or changes their statuses, descriptions or evidence.
The existing matrix was reconciled to its current row dispositions; all 54
behavior rows and all other top-level fields remain unchanged.

From the repository root:

```sh
# Read-only consistency check (appropriate for CI)
python3 tools/restoration_matrix_summary.py
# Deliberate reconciliation after an authorized row change
python3 tools/restoration_matrix_summary.py --write
# Test the utility with synthetic matrices
python3 -m unittest discover -s tools/tests -p test_restoration_matrix_summary.py
```

A summary mismatch is a validation failure; do not hand-maintain the aggregate.
The writer performs validated same-directory atomic replacement, and does nothing
when the summary already matches. Invalid schema, duplicate JSON keys or row IDs,
missing dispositions, or malformed row identities fail rather than rewriting the
matrix. The synthetic tests assert row preservation and idempotence. Aggregate
counts are inventory counts only, not new test results or acceptance evidence.
