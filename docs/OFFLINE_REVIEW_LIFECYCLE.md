# Offline review lifecycle and temporal regression contract

This contract concerns **neutral offline validation infrastructure**, such as
format checks, schema review, and local documentation checks. It is not a
specification for application behavior, task scheduling, or automation logic.
The test-only trace oracle in
[`tools/tests/test_offline_review_lifecycle_contract.py`](../tools/tests/test_offline_review_lifecycle_contract.py)
provides one executable reference for the examples below. It cannot establish
that the application or production tooling meets this contract.

## Outcome boundaries

| Event | Meaning in a review trace |
| --- | --- |
| `register` | A named check and generation are known; outcome is pending. |
| `start` | The named check actually began. |
| `passed` / `failed` | The named running check reached its own terminal result. Neither implies another check ran, failed, or stopped. |
| `cancel-request` | A request was made to stop a running check. This is not yet a terminal result. |
| `cancelled` | The requested cancellation reached an acknowledged terminal outcome. It is neither a pass nor a failure. |
| `not-run` | A pending check was never started. |
| `stop` | An explicit review-wide stop was recorded. No new checks start or register after it. Every registered check must have an explicit terminal outcome before the stopped review is considered accounted for. |
| `stale-discarded` | An older-generation event was observed and ignored; it does not alter the newer generation. |

A terminal result belongs to one named check and its generation. No implicit
whole-review stop follows a local failure. A newer generation cannot overwrite
unfinished work; a late result cannot overwrite a newer record. An already
terminal generation cannot be changed by a duplicate result. Cancellation may
be acknowledged only after the matching request. This simplified synthetic
contract does not model whether a real runner returns a result during a
cancellation race; production tests would need an explicitly agreed resolution
policy before adopting this oracle.

These are trace semantics, not rules for selecting, initiating or retrying
checks. There is no runner or scheduler in the test module. The fixture oracle
only accepts/rejects authored event sequences and reports their final labels.

## Temporal regression strategy

1. Use fixed synthetic monotonic ticks and explicit event sequence numbers.
   Monotonic ticks may tie; sequence numbers decide tie order. Do not sleep or
   depend on wall-clock time, local resources or network availability.
2. Keep check identity and generation in every check-scoped event. A stale event
   is explicitly recorded as discarded; it is not a new terminal result.
3. Verify positive and negative cases using the same oracle: independent labels
   after local failure, acknowledgement versus request, stop accounting, no
   post-stop starts, stale-generation isolation, tied ticks, regressing time,
   duplicate terminal outcome. Each fixture has an explicit expected result.
4. When adapting this strategy to actual neutral infrastructure, add a fixture
   at the real boundary and compare its observable output against the contract.
   Until then, report these tests as synthetic oracle checks only, not proof of
   production lifecycle behavior, latency, or cross-process isolation.

Run the standalone test module using the standard library:

```sh
python3 -m unittest discover -s tools/tests -p test_offline_review_lifecycle_contract.py
```

## Relationship to evidence records

[`VALIDATION_EVIDENCE.md`](VALIDATION_EVIDENCE.md) defines the separate P0
report format for claims after offline checks. Do not duplicate that schema in
lifecycle traces. The report's `passed`, `failed`, `skipped`, `not-run` statuses
are coarse check results; the trace's `pending`, `running`, `cancelling`, and
`cancelled` are runtime lifecycle observations, not fields in that report. A
cancelled check that actually began must not be relabelled `not-run` or
`skipped`, or turned into a pass. If cancellation needs a durable result record,
extend the evidence schema explicitly before representing it; until then keep
that outcome in a separate review note and do not claim complete evidence for
it. Never use a synthetic trace as proof that a real check was executed.

The existing [testing guide](TESTING.md) remains the application verification
reference. This contract neither changes it nor supplies acceptance evidence
for any capability.
