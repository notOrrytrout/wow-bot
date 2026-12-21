## ADDED Requirements

### Requirement: Facing and deadline diagnostics distinguish missing evidence from failed validation

The worker SHALL summarize observed orientation outcomes at request resolution
without emitting a record for each incoming observation. Evidence it cannot
establish, including original packet receipt, SHALL NOT be inferred. Deadline
records SHALL distinguish configured timing from observed elapsed time.

#### Scenario: An orientation sample arrives but does not confirm facing

- **WHEN** a pending facing request receives a position observation that does not satisfy the existing validation
- **THEN** the terminal record distinguishes the observed mismatch from no usable observation.
- **AND** diagnostic sampling cannot alter action acceptance or the existing fallback deadline.
