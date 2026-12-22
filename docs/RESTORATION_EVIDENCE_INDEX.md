# Restoration evidence: authoritative index and limits

This index explains how to read the existing historical sources without
recreating them. It is not a replacement for their capability-level findings,
and does not upgrade any acceptance status. It records no new application test
results.

## Source of record by question

| Question | Existing source of record |
| --- | --- |
| What historical sources were discoverable? | [Legacy source inventory](LEGACY_SOURCE_INVENTORY.md), [machine-readable source comparison](LEGACY_SOURCE_COMPARISON.json) |
| What did the restoration plan review and identify? | [Plan and source audit](LEGACY_RESTORATION_PLAN_AUDIT.md), [restoration matrix](RESTORATION_MATRIX.json) |
| What was checked in the earlier restoration batches? | [Initial verification](LEGACY_RESTORATION_VERIFICATION.md), [third-batch verification](LEGACY_RESTORATION_THIRD_BATCH.md) |
| What was checked in the December offline reliability review? | [2026-12-21 reliability audit](OFFLINE_RELIABILITY_AUDIT_2026-12-21.md), including its verification scope and remaining work |
| Which baseline requirements still lack complete acceptance? | [Capability traceability](TRACEABILITY.md) and the linked OpenSpec requirements |
| How should new check results be recorded? | [Revision-specific evidence contract](VALIDATION_EVIDENCE.md) |
| What is the test strategy? | [Testing](TESTING.md) for project-specific evidence; [offline lifecycle contract](OFFLINE_REVIEW_LIFECYCLE.md) for synthetic neutral infrastructure traces |

Use links to the original documents/matrices rather than copying their many rows
or adding a second inventory. If one of those sources is revised, update its
status in place according to its own criteria.

## Historical results are revision- and scope-specific

| Historical record | Revision identified by that record | Reported offline results (not rerun here) |
| --- | --- | --- |
| [Initial verification](LEGACY_RESTORATION_VERIFICATION.md) | Starts at `49c2dc231059f8f743d87a02d62c9fede908f8b4`; implementation refs `247df02`, `e10c31b` | Integrated workspace: 703 passed, 0 failed; two data-dependent fixtures separately. |
| [Third batch](LEGACY_RESTORATION_THIRD_BATCH.md) | Baseline `8afa9fc9163040169e6f8e6ed839ef1a96b5b121`; verified implementation ref `1ade328` | Locked workspace: 727 passed, 0 failed, 2 ignored; two local data-dependent fixtures separately. |
| [Plan audit](LEGACY_RESTORATION_PLAN_AUDIT.md) | Refers to the then-current revision and its previous test evidence | Reports the 727-test workspace result plus two separately passing fixtures; the documentation audit did not rerun the tests. |
| [December reliability review](OFFLINE_RELIABILITY_AUDIT_2026-12-21.md) | Baseline `c96ee64b727fb257a3b780bdad69d5b00eacc619`, then listed implementation commits | Baseline 690 ordinary tests across seven core crates and the CLI; combined changes 703 ordinary tests for that scope, nine ignored by default; eight data-dependent fixtures separately, 39 selected Python tests. The microbenchmark and service suite were not run. |

The abbreviated historical refs are quoted identifiers from the source material,
not full-revision assertions in the new evidence schema. The numbers refer to
different revisions, check scopes, fixtures, and profiles. Do not add, subtract,
or rank their totals as evidence of regression or improvement. A repeated
historical result is not a second independently executed run. A passing subset
is not equivalent to a fully passing workspace or application acceptance.

## Interpretation rules

- **Historical reported:** the linked source reports a result; this index has
  not independently reproduced it.
- **Partial:** some implementation or verification evidence exists, but a
  requirement still lacks full acceptance according to the traceability source.
  The existing traceability record, not this document, owns capability status.
- **Unverified:** source presence, test names, comparison leads, or incomplete
  provenance are not proof of successful execution. Do not convert them to a
  passed result.
- **Skipped/not run:** required fixture unavailability or deliberate omission
  remains visible in the corresponding revision-specific report; neither is a
  successful check. A separate successful fixture run does not retroactively
  change the main suite's skipped/ignored count.
- **Fresh evidence:** record only actual checks for a fully identified revision,
  worktree status, platform, build/check context and fixture availability using
  the single validation evidence contract. Link that result from an appropriate
  existing record if acceptance criteria are met; otherwise retain `PARTIAL`
  or unverified status.

This index deliberately makes no claims about unidentified historical source
files, live results, or behavior outside the neutral offline review scope.
