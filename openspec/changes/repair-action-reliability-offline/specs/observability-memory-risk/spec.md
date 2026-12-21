## ADDED Requirements

### Requirement: Capture efficiency preserves diagnostic quality

Capture SHALL enforce its existing history limits, metadata projection and
quality accounting, with a final bounded read and incremental retained-byte
accounting. Performance data SHALL distinguish measured worker evidence
from estimates or external benchmark measurements.

#### Scenario: A preserved capture workload is replayed offline

- **WHEN** the same event streams are replayed into baseline and candidate builds
- **THEN** retained projected records and reported quality are compared alongside CPU and memory.
