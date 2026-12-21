## ADDED Requirements

### Requirement: Operator receipts distinguish dispatch from confirmation

Retain bounded per-lane receipts using the existing local control channel.
Receipt retrieval SHALL NOT require diagnostic history. An unconfirmed or
unknown outcome SHALL NOT trigger automatic resubmission.

#### Scenario: Diagnostic history does not contain the terminal event

- **WHEN** a worker reports completion on the matching worker generation
- **THEN** the operator may retrieve the retained receipt without reading a diagnostic file.
