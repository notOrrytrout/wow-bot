# Offline engineering backlog

This is the forward-looking ledger for scoped offline engineering batches. Record
one bounded batch before implementing it; commit/push only the reviewed scope,
record targeted results separately from hosted and native acceptance, and clear
only that batch's scratch. Do not use this ledger as feature-parity evidence.
See [revision evidence](VALIDATION_EVIDENCE.md) and [traceability](TRACEABILITY.md).

## Completed batch — protected review-store correctness

**State:** implemented, locally verified, upstream and hosted checks passed.
Planned in `e4c0aed` against baseline `21cb94a` (offline review utility,
cancellation evidence, and Windows prefix correction); implemented in full
revision `00801c4e85eca2b33bd50764aed6e8f0e3c18588`.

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
and Windows-target type checking passed. Native hosted results below are tied to
exact revisions; native ACL support remains unverified.

## Hosted verification handoff — 2026-12-22 UTC

All three push workflows for each exact revision below completed successfully.
The previously failing Windows example-configuration test passed on the corrective
revision and its successor. These are immutable revision-specific results, not
claims that future commits or the entire live runtime have been verified.

| Revision | Offline engineering | Offline CLI | Windows x64 |
| --- | --- | --- | --- |
| `21cb94a26dea455ed0ec214db56ccf183df33ba7` | [passed](https://github.com/notOrrytrout/wow-bot/actions/runs/50977061497) | [passed](https://github.com/notOrrytrout/wow-bot/actions/runs/50977061808) | [passed](https://github.com/notOrrytrout/wow-bot/actions/runs/50977061510) |
| `00801c4e85eca2b33bd50764aed6e8f0e3c18588` | [passed](https://github.com/notOrrytrout/wow-bot/actions/runs/50977819837) | [passed](https://github.com/notOrrytrout/wow-bot/actions/runs/50977819628) | [passed](https://github.com/notOrrytrout/wow-bot/actions/runs/50977819616) |

The Windows path-prefix regression is closed for these hosted checks. The
private-file helper still deliberately reports unsupported without a verified
native ACL backend. Persistent review metadata and the mock advisory boundary
remain offline-only; they are not integrated live capabilities. No additional
implementation batch is implied by recording this handoff.
