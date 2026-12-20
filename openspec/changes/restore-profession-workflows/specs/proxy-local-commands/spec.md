## ADDED Requirements

### Requirement: Typed local craft request

The configured command surface SHALL accept a single reviewed recipe as a typed request, not interpret arbitrary spell or object commands as crafting.

#### Scenario: The player requests a single reviewed recipe

- **WHEN** the authorized configured lane receives `.bot craft <recipe>` or the opt-in local debug sender's typed craft request
- **THEN** the worker reuses the same live validation and outcome evidence for both entry points.
