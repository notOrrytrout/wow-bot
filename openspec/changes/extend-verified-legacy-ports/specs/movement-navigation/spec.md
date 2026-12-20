## ADDED Requirements

### Requirement: Observed ground is within the movement budget

A terrain-only ground step SHALL use its actual sampled floor and respect the existing three-dimensional movement budget.

#### Scenario: Ascending terrain takes up part of the movement budget

- **WHEN** a horizontal step would exceed the movement limit after placing it on the observed floor
- **THEN** the worker shortens and samples that point again or holds without relaxing the discontinuity limit.
