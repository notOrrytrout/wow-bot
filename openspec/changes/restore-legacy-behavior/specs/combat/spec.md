## ADDED Requirements

### Requirement: Shared voluntary pull safety
The system SHALL use the same observed health, mana, level and hostile-cluster checks for optional quest, goal, and grind pulls. It SHALL recheck grounded quest or goal work if deferred before dispatch. Direct defense SHALL continue to use its existing authoritative validation path.

#### Scenario: An optional quest target becomes unsafe during approach
- **WHEN** observed pack risk exceeds the voluntary pull limits on resume
- **THEN** the worker defers the optional attack
- **AND** an observed attacker is still handled by the separate defensive path

### Requirement: Optional caster reposition is bounded
An eligible solo caster MAY try at most one short grounded reposition in a confirmed encounter through the existing route planner. Active casting, stronger threats, and failure to prove a safe short route SHALL return control to normal defense without retrying the maneuver.

#### Scenario: The direct attacker begins casting
- **WHEN** a tactical reposition is already queued
- **THEN** newly observed casting preempts the reposition
