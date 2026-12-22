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

## Offline operator utility

The separate `offline-review-records` example is a local utility over these same
APIs. Supply an explicit existing directory dedicated to your review metadata,
not a runtime configuration or another person's directory. The first successful
open may create a private child directory. No mission, bot, server, or live
provider is contacted. JSON output contains only schema-defined metadata.

```sh
cargo run --locked --offline -p wow-infra --example offline-review-records -- --help
cargo run --locked --offline -p wow-infra --example offline-review-records -- --root EXISTING_DIRECTORY review-list
```

Use `review-create`, `review-ack`, `review-cancel`, and `review-delete` for explicit
inert review changes. `review-delete` requires a terminal review. Diagnostic
commands use the library's default retention; `diagnostic-clear --confirm`
requires an explicit flag. Explicit clear uses the same private store and schema
checks without time-dependent pruning, so a clock rollback cannot prevent a
valid store from being cleared. It does not overwrite malformed records.
Opening/listing diagnostic records may apply lazy
retention. No command grants execution authorization. On unsupported private-file
platforms the utility fails closed rather than creating a less private store.

The example's parser and synthetic fixture tests are in the existing offline CI:
`cargo test --locked --offline -p wow-infra --example offline-review-records`.
This available offline utility is not an integrated mission store, learned-memory
runtime, or end-to-end takeover/restart implementation. The advisory boundary is
also offline-only; see [offline advisory](OFFLINE_ADVISORY_PROVIDER.md).

## Last observed mission (legacy assignment-store reference)

The legacy supervisor had a durable mission assignment store. Main's separate
`MissionReviewStore` reuses the private local record envelope and atomic
replacement contract to preserve one **redacted observation** across reopening
or process restart. `MissionReviewSummary::from_observation` accepts Main's typed
`Mission` and revision but stores only its category, observed mission ID, revision
and observation timestamp. Target data, goal text, permissions and executable
instructions are never saved. Revision values describe the observed process, not
a new worker's validity stamp. A saved category cannot reconstruct or authorize
an active mission. This is a partial, operator-review-only port; there is no
startup hook, automatic resume, assignment dispatch, or live integration.

Use the existing offline review-records utility with an explicitly selected local
review directory. `mission-save-kind KIND ID REVISION` records closed-category
metadata entered by the operator, `mission-summary` displays the last saved
observation, and `mission-clear --confirm` explicitly clears it. Stale local
handles and older observation timestamps are rejected. This is not full legacy
assignment persistence and no runtime or live acceptance is claimed.

## Durable reviewed outcome memory

The legacy memory implementation retained outcomes across restarts. This bounded
operator-reviewed portion uses `ReviewedOutcomeMemory` and the existing private
versioned record envelope instead of a separate storage implementation. Each
record retains a closed observation category, outcome label, reviewer-declared
source kind, complete lowercase source revision, local ID and review timestamp.
No arbitrary text, targets, credentials, observations of third-party players,
permissions, executable decisions, or live model context are stored. Source
labels and revision IDs are provenance assertions, not proof of correctness.

The offline review utility supports `memory-add KIND OUTCOME SOURCE REVISION`,
`memory-list`, `memory-delete ID`, and `memory-clear --confirm`. Kinds are
`task_outcome`, `mission_review`, `state_ownership`, `human_handoff`, `data_integrity`.
Outcome values are `confirmed`, `rejected`, `incomplete`; sources are
`offline_fixture`, `historical_report`, `operator_observation`. The store rejects
malformed revisions, over-capacity writes, backwards timestamps, stale local
handles and invalid persisted records. Retention is bounded to 128 records;
records are not silently evicted. Explicit deletion is not forensic erasure.
No automatic learning, live decision consultation or runtime integration is
provided. This is the inspectable user-reviewed portion of persistence, not
full legacy learned-memory parity.
