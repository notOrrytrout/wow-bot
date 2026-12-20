## ADDED Requirements

### Requirement: Scoped inspection of search and session memory
The system SHALL expose evidence from the selected lane and run without presenting absent evidence as an empty result. Memory diagnostics SHALL NOT expose raw backend records or claim persistence for session observations.

#### Scenario: An operator inspects a worker snapshot
- **WHEN** the operator checks search, objectives, blockers, or memory for a lane and run
- **THEN** the response reports freshness and whether the selected evidence was recorded
- **AND** memory inspection returns only scoped counts of fresh remembered service locations
