## ADDED Requirements

### Requirement: Explicit stop and mission survive an ordinary reconnect

A same-character headless reconnect SHALL NOT reinstall a default mission
over an existing mission or undo a player's explicit request to keep the bot off.

#### Scenario: The realm reconnects a previously stopped lane

- **WHEN** the same confirmed character reenters after a connection interruption
- **THEN** the original mission is kept and the bot stays off until explicitly re-enabled.
