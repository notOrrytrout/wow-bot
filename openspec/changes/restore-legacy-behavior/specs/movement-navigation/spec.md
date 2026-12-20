## ADDED Requirements

### Requirement: Ground splines are sampled from current bounded observation
The runtime SHALL use a supported authoritative linear path and its duration for multi-segment ground projection, without projecting a nonlinear route or replacing a newer observed object position.

#### Scenario: A current linear spline turns before arriving
- **WHEN** the current object event supplies a supported bounded path and duration
- **THEN** the projected position follows those segments
- **AND** a stop or replacement with newer movement evidence supersedes the projection

### Requirement: An observed transport passenger does not issue ground movement
The runtime SHALL use authoritative attachment and validated authored exits for transport continuation. Unknown attachment, a different transport, or a wrong floor SHALL NOT authorize a ground exit.

#### Scenario: A passenger is already attached on a same-map elevator
- **WHEN** the movement task can identify the observed platform and a unique validated authored exit near the requested destination floor
- **THEN** the same task waits for authoritative detachment at that floor before resuming ground movement
- **AND** it does not synthesize boarding or detachment
