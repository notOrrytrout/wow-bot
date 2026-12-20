## ADDED Requirements

### Requirement: Grounded hostility and actual action pacing

Combat SHALL distinguish known friendly targets from uncertain relation
and SHALL NOT start the normal survival cooldown for a spatially deferred
or rejected action.

#### Scenario: A ready defensive action was not sent

- **WHEN** validation rejects or defers the selected survival action
- **THEN** the next eligible defense does not inherit a cooldown for that unexecuted action.
