## ADDED Requirements

### Requirement: Fresh direct threats preempt optional recovery

The worker SHALL prioritize fresh directly targeting hostile-unit evidence over optional food, drink, and local debug work.

#### Scenario: The attacker becomes visible before the player's combat flag changes

- **WHEN** the authorized worker observes a current hostile unit targeting the player
- **THEN** it does not wait for the player's own combat flag before releasing optional recovery or a pending debug request and running the normal survival decision.

### Requirement: Observed group threat and interrupt eligibility

Group combat policy SHALL use current server-observed roster, enemy casts and threat evidence rather than party proximity or assumed peer readiness.

#### Scenario: An engaged enemy casts against an observed group member

- **WHEN** a fresh, actionable hostile cast is observed against a confirmed group member
- **THEN** the worker may attempt one locally validated interrupt for that cast, without assuming another worker is assigned or that the cast stopped.

#### Scenario: A non-tank approaches the assigned tank's known threat

- **WHEN** the tank is observed alive and the server threat table is current
- **THEN** the worker may hold discretionary group damage without changing player defense behavior or guessing a taunt target.
