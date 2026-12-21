## ADDED Requirements

### Requirement: A non-actionable direct questgiver response does not monopolize acquisition

An authoritative direct dialog that reports unmet requirements SHALL NOT be
treated as a new offer or turn-in success. On a matching acquisition request,
the scheduler takes the response as evidence to defer revisiting that giver
and allow other eligible work.

#### Scenario: The available marker leads to an incomplete items dialog

- **WHEN** a questgiver advertised as available replies directly that the requirements for an active quest are incomplete
- **THEN** the matching interaction is resolved without claiming quest progress.
- **AND** it does not trigger immediate reinteraction with the same giver.
- **AND** other quest work and later authoritative actionable offers remain eligible.
