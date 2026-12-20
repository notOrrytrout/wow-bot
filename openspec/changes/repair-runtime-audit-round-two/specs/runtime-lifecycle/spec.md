## ADDED Requirements

### Requirement: Managed startup reports readiness from the running supervisor

Managed startup SHALL NOT report success from process existence alone.
The readiness report SHALL refer to the current supervisor process and follow
worker readiness, listener binding and local operator endpoint creation.

#### Scenario: The supervisor exists without initialized workers

- **WHEN** a new supervisor process is present but the matching readiness marker is absent
- **THEN** the service wrapper continues waiting and reports a startup failure if its deadline expires.

### Requirement: Attended observations have current connection authority

Deferred movement predictions and attended observations that can change player or
session state SHALL NOT supersede newer ownership, world or connection evidence.

#### Scenario: A superseded attended bridge emits a late observation

- **WHEN** a newer connection has become active for a configured lane
- **THEN** the retired bridge's late observation cannot update that lane.
