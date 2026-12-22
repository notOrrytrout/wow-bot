# Offline operator review records

`wow-infra::review_records` provides two local, versioned, inert data stores:
`AssignmentReviews` for closed review categories and their explicit review or
cancellation status, and `DiagnosticMemory` for bounded non-sensitive diagnostic
categories. Neither store accepts arbitrary targets, instructions, credentials,
raw observations, or free-text payloads. Loading a record does not execute,
schedule, activate, or resume anything. Review acknowledgement is not authorization.

The shared persistence contract bounds file size and record counts, rejects
unexpected schema versions and invalid records, uses the protected-path helper
and existing atomic snapshot publication, and rejects stale sequential handles.
Diagnostic retention is enforced on explicit access; clear and delete update
only the current file. They are not forensic erasure. No remote storage or live
runtime wiring is provided. Use a dedicated local root and single operator writer;
this is not a cross-process lock, concurrent filesystem defense, or power-loss
fsync guarantee. The protected API is intentionally unsupported on platforms
without verified private-file support. See [private files](PRIVATE_FILES_AND_MATRIX_VALIDATION.md).

Synthetic verification from the repository root:

```sh
cargo test --locked --offline -p wow-infra --lib review_records::
```

These review-record tests do not establish the legacy mission store, learned
memory, or live restart behavior. Real operator takeover/restart acceptance and
any runtime integration remain separate, unverified requirements.
