## ADDED Requirements

### Requirement: Observed recovery actions

The worker SHALL use typed recovery and pet commands only while their corresponding server evidence is current.

#### Scenario: A dead character has a self-resurrection option

- **WHEN** the current unreleased character has a nonzero server-selected self-resurrection option and recovery is safe
- **THEN** the worker attempts self-resurrection at most once before waiting briefly and falling back to normal spirit release if still dead.

#### Scenario: A pet remains engaged during retreat

- **WHEN** escape movement has been observed, an owned live pet remains engaged with a single attacker, and there is no observed need for it to defend the player
- **THEN** the worker may request pet follow once without changing pet reaction or autocast.
