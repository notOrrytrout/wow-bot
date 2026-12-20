## ADDED Requirements

### Requirement: Server-driven transfer owns the character position

The configured proxy SHALL hold ordinary bot commands once it observes an official server-driven transfer and invalidate work stamped for the old position or world. It SHALL leave destination selection and acknowledgements to the existing server/client flow.

#### Scenario: A cross-map transfer is pending

- **WHEN** the server signals a configured character's pending transfer
- **THEN** no ordinary bot action queued for the old world may be sent, and the worker resumes only after authoritative arrival and the existing normal acknowledgement.

#### Scenario: An official same-map relocation arrives

- **WHEN** the server's near-relocation correction identifies the current player
- **THEN** the old route is discarded before normal acknowledgement and subsequent actions must use the new authoritative position. The proxy does not attempt to initiate or redo the move.
