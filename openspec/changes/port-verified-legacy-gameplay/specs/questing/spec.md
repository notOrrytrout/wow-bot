## ADDED Requirements

### Requirement: Frostmane Hold exploration

The worker SHALL restrict explicit Frostmane Hold exploration to the verified trigger for active quest 287, without inferring server credit.

#### Scenario: The kill objective is already satisfied

- **WHEN** the server journal confirms five Frostmane Headhunter kills and the current safe on-foot player is stationary inside the verified map 0 trigger
- **THEN** the worker may send trigger 169 once for the active quest and session and awaits authoritative quest completion before turn-in.
