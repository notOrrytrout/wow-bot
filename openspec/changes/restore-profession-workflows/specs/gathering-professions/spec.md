## ADDED Requirements

### Requirement: Verified direct item production

An explicit craft request SHALL use a reviewed stock recipe, current known spell and skill, authoritative materials, and required observed tool/station where applicable.

#### Scenario: A permissible craft request has no observed product

- **WHEN** the requested single craft was sent but either its matching cast result or expected inventory gain is missing
- **THEN** the worker does not infer success or automatically retry that request.

### Requirement: Explicit Skinning scope

A Skinning gather mission SHALL target only a live server observation of an eligible dead creature with the stock skinnable flag, current skill and known tool evidence.

#### Scenario: A target has a different harvesting profession

- **WHEN** the corpse uses the shared skinnable flag for a special mining, herbalism or engineering interaction
- **THEN** an ordinary Skinning mission does not cast on it.

### Requirement: Optional explicit profession selection

The worker SHALL honor configured primary choices only where the observed character has an available primary slot, without replacing learned skills.

#### Scenario: First Aid training is optional

- **WHEN** First Aid is configured and an eligible matching trainer list is already open
- **THEN** the worker may train from that list after higher-priority service without starting a First Aid-only detour.
