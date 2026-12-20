## ADDED Requirements

### Requirement: Evidence-bounded local objective exploration
After an eligible creature, item-source, or resource search exhausts trusted hints, the system MAY explore around a stable, already-reached grounded hint. It SHALL validate floor, route, same-map bounds, and current threat evidence before moving. It SHALL NOT authorize an interaction or infer objective credit from the search.

#### Scenario: Trusted hints are depleted
- **WHEN** the player has reached a trusted hint and no valid target is visible
- **THEN** the scheduler may try up to eight distinct directions around that anchor at 25 yards
- **AND** it may expand to one 50-yard ring only when independent nearby objective evidence supports it

#### Scenario: A sweep is exhausted
- **WHEN** all eligible candidates have been visited or rejected
- **THEN** the system defers the unsupported search or chooses other actionable work
- **AND** elapsed cooldown alone does not restart the sweep

#### Scenario: Current local exploration is superseded
- **WHEN** a newly usable authoritative target, higher-priority survival work, or mission replacement supersedes a local exploration move
- **THEN** movement no longer serves the obsolete work
- **AND** the next action is authorized through the normal movement and quest policy

### Requirement: Exact slotless scripted lessons
For an explicitly supported slotless lesson, the system MAY use the existing typed quest-item path when the authoritative active definition, class, owned item metadata, and eligible nearby target agree. It SHALL NOT invent a numeric slot, route toward an unconfirmed target, or treat a sent item action as quest completion.

#### Scenario: A supported hunter lesson requests item use
- **WHEN** the hydrated active incomplete quest, observed hunter state, owned rod, item use metadata, and exact live same-map creature are eligible
- **THEN** the worker may send one grounded item action for that active lesson in the current session
- **AND** only authoritative quest completion can unlock turn-in
