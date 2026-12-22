# Offline engineering backlog

This is the forward-looking ledger for scoped offline engineering batches. Record
one bounded batch before implementing it; commit/push only the reviewed scope,
record targeted results separately from hosted and native acceptance, and clear
only that batch's scratch. Do not use this ledger as feature-parity evidence.
See [revision evidence](VALIDATION_EVIDENCE.md) and [traceability](TRACEABILITY.md).

## Current batch — protected review-store correctness

**State:** implemented and locally verified; hosted checks pending. Planned in
`e4c0aed` against baseline `21cb94a` (offline review utility, cancellation evidence,
and Windows prefix correction). The previous native Windows corrective job was
still pending when this entry was updated.

- Share private regular-file metadata checks (including hard-link and mode checks)
  between the protected filesystem helpers and inert local record storage.
- Reject multiply linked files before attempting permission changes and verify
  synthetic external fixtures remain unchanged. Do not claim race-free or native
  ACL guarantees.
- Provide an explicit, private-store-only deletion path for diagnostic metadata
  after a clock rollback. Retention and corruption checks remain fail-closed;
  do not make records executable, auto-resumable, or externally connected.
- Exercise the new changes with focused synthetic tests, the existing offline
  review utility tests, formatter/lint checks and scoped hosted CI.
- Keep historical checkouts unchanged and remove only migration-created scratch.

**Acceptance:** no duplicated private metadata policy; no mode mutation of a
linked target; explicit clearing works even after a clock rollback, while invalid
and stale data cannot be silently overwritten; evidence is revision-specific.

**Excluded:** live provider or game-runtime wiring, native Windows ACL backend,
full runtime acceptance, private data migration, and execution of saved records.

**Local verification:** 42 standalone Python tests, 3 protected-path tests,
10 review-record tests, 2 offline utility tests, and 1 first-run template test
passed (58 total). Scoped Clippy, formatting, matrix consistency, workflow syntax
and Windows-target type checking passed. Native hosted results and native ACL
support remain unverified. See the implementation commit containing this status
update and revision-specific evidence; this is not game-runtime acceptance.
