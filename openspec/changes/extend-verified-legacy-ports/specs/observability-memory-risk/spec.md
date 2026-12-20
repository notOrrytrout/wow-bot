## ADDED Requirements

### Requirement: Scoped reconnect death-risk memory

A configured worker SHALL retain only its bounded, unexpired death-risk evidence across reconnects for the same confirmed character.

#### Scenario: The same character returns to the same worker

- **WHEN** the server authoritatively confirms the same character after reconnect
- **THEN** that worker may reuse the current death-risk evidence subject to the existing map, location and expiry checks.

#### Scenario: A different character enters or memory is forgotten

- **WHEN** a different character is confirmed or the authorized forget control is applied
- **THEN** the reconnect death-risk evidence is cleared. Only aggregate scope and count may be reported in memory inspection.
