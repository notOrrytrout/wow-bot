## ADDED Requirements

### Requirement: Character-scoped state rehydrates at explicit identity changes

The worker SHALL discard previous character capabilities and inventory
when the server confirms a different character, and SHALL distinguish
an observed empty inventory from an incomplete observation.

#### Scenario: The same character transfers maps

- **WHEN** the server confirms a map transition for the same character
- **THEN** character-level quest, skill and spell evidence is retained, while world-dependent inventory authority is refreshed.
