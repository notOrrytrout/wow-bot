# Revision-specific validation evidence

Existing audit documents summarize earlier runs with different source revisions and
fixture availability. Keep those historical results as historical evidence. This
format records one reviewer's explicit assertions for one source revision;
recording a file does **not** execute a check, prove a claimed result, or change
capability traceability.

Use the standard-library-only `tools/validation_evidence.py` for both validation
and canonical recording. Both operations call the same validation contract. It
requires a complete Git object ID, observed worktree state, and a separate result
for each named check. Use repository-relative input and output paths. Keep notes
short and non-sensitive; never include credentials, account information, private
paths, raw logs, or external service details. Do not label a result `passed`
unless the actual check was performed successfully on the identified source.

## Schema versions 1 and 2

```json
{
  "schema_version": 1,
  "revision": {
    "commit": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "worktree": "clean"
  },
  "context": {
    "platform": "macos",
    "architecture": "aarch64",
    "dependency_lock": {"kind": "not-applicable", "digest": null}
  },
  "checks": [
    {
      "id": "unit",
      "status": "passed",
      "fixture": "not-required",
      "mode": "test",
      "profile": "test",
      "counts": {"passed": 4, "failed": 0, "skipped": 1},
      "note": ""
    },
    {
      "id": "fixture-review",
      "status": "skipped",
      "fixture": "unavailable",
      "mode": "test",
      "profile": "test",
      "counts": null,
      "note": "Required local fixture not present"
    },
    {
      "id": "format",
      "status": "not-run",
      "fixture": "not-required",
      "mode": "format",
      "profile": "not-applicable",
      "counts": null,
      "note": "Outside this review"
    }
  ]
}
```

Version 2 adds the optional terminal status `cancelled` with the same field layout. Version 1 remains accepted and is not silently upgraded; use version 2 to represent an acknowledged cancellation after a check started. CI may still emit version 1 when cancellation is not recorded.

The example is entirely synthetic; its revision and check counts are not actual
project results. `revision.commit` is a full lowercase 40-character (SHA-1) or
64-character (SHA-256) Git ID. `worktree` is `clean`, `dirty`, or `unknown`.
A dirty/unknown tree is explicitly **not** exact committed-tree evidence. For
consumers requiring exact committed-tree results, use `--require-clean` and
`--expected-commit` together. This compares assertions; it does not inspect Git.

- `context.platform` is `linux`, `macos`, `windows`, `other`, or `unknown`;
  `architecture` is `x86_64`, `aarch64`, `x86`, `other`, or `unknown`. No hostnames
  or local paths are stored. `dependency_lock` has kind `sha256` with the full
  lowercase digest of the relevant lock file, or `not-applicable`/`unknown`
  with `digest: null`. The validator checks the shape of a supplied identity,
  not the file's contents; record its actual digest only when it was checked.
- Each check records `mode`: `test`, `build`, `check`, `lint`, `format`, `review`,
  or `other`. Its `profile` is `dev`, `test`, `release`, `not-applicable`, or
  `unknown`. Use `not-applicable` for checks without a build profile (including
  standard-library-only Python tests). Use `unknown` when evidence is incomplete.
- `status` is `passed`, `failed`, `skipped` (deliberately bypassed), or `not-run`
  (not attempted). Skipped/not-run require a note, and neither may carry counts.
- `fixture` is `not-required`, `available`, `unavailable`, or `unknown`.
  A check requiring an unavailable or unknown fixture cannot be recorded as
  passed. Do not interpret a missing fixture as a successful check.
- In schema version 2 only, `cancelled` is a distinct acknowledged terminal outcome for a check that started but did not finish normally. It requires a nonempty note; partial counts may be supplied if observed, or left null. A cancellation is not a pass, a failure, a skip or a claim that the check ran to completion. Existing v1 reports cannot use this status.
- `counts` is `null` for a non-test check or unavailable counts, otherwise
  three nonnegative integer fields (`passed`, `failed`, `skipped`). A passed
  test suite must report at least one pass and zero failures; an overall
  check may fail independently of individual test counts (for example, an
  environmental or runner failure). Distinguish skipped tests from a wholly
  skipped check.
- IDs are unique, lowercase ASCII starting with a letter, up to 80 characters,
  using digits, period, hyphen or underscore. Notes are at most 240 characters
  on one line. All schema fields are required; unexpected fields and duplicate
  JSON keys are rejected.

The output is deterministic canonical JSON (checks sorted by ID, object keys
sorted, terminal newline). It intentionally has no implicit wall-clock time or
machine-specific paths. The recorder validates the entire input before replacing
an output file; invalid input cannot overwrite a previous valid report. Record
only actual human/CI assertions, leaving old reports intact under distinct names.

## Commands

From the repository root, after creating an input report from reviewed evidence:

```sh
python3 tools/validation_evidence.py validate review-input.json
python3 tools/validation_evidence.py record review-input.json review-record.json \
  --expected-commit aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa --require-clean
python3 -m unittest discover -s tools/tests -p test_validation_evidence.py
```

Replace the example commit and file names with the checked revision and your
chosen relative paths. A nonzero validation exit means the evidence is malformed
or fails the requested revision constraint. A zero exit does not validate the
underlying claims, signify that every check passed, or establish live acceptance.
No command here runs the application or connects to a service.
