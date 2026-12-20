## ADDED Requirements

### Requirement: Verified gathering interactions

The worker SHALL distinguish the stock fishing flow from unsupported generic node gathering.

#### Scenario: A fishing attempt uses existing typed dispatch

- **WHEN** an authorized mission has the known fishing spell, an observed equipped pole and a safe stationary character
- **THEN** the worker may cast, interact with one newly observed ready bobber owned by that character, and accept loot only from the matching server response.

#### Scenario: A generic gathering node is visible

- **WHEN** a generic resource node has no verified typed lock-specific action
- **THEN** the worker reports the limitation instead of repeatedly dispatching a generic interaction.
