## ADDED Requirements

### Requirement: Quest search progresses when one collection item has no source evidence

An empty destination list SHALL NOT hide a later usable authored source.
Retained exhausted search results SHALL NOT consume all active sweep capacity.

#### Scenario: A quest has two incomplete collection items

- **WHEN** no live target is known and only the second item has grounded destinations
- **THEN** the resolver returns the second item's usable authored destinations.

#### Scenario: Old search rings are exhausted

- **WHEN** many retained sweeps have exhausted their routes and a new valid anchor is reached
- **THEN** the new sweep is admitted without repeating the already exhausted rings.
