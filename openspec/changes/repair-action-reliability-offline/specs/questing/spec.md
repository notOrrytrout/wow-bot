## ADDED Requirements

### Requirement: Preparation does not start the quest response deadline

A deferred quest action SHALL NOT be considered sent. Pending facing SHALL
advance on a bounded independent deadline and revalidate before dispatch.
An unrelated giver response SHALL NOT satisfy the pending interaction.

#### Scenario: An NPC interaction first needs facing

- **WHEN** a valid NPC interaction requires turning toward its target
- **THEN** no quest-response deadline starts until the original interaction is sent.
- **AND** a confirmed facing update or bounded fallback allows one revalidated resume.
