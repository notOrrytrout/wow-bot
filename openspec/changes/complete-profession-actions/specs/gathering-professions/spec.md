## ADDED Requirements

### Requirement: Explicit item profession requests

A profession request that consumes or changes an existing item SHALL target only the exact current owned item selected by the operator, and SHALL require current skill, known spell, eligible material or equipment, and applicable reagent or tool evidence.

#### Scenario: The owned item changes before the action

- **WHEN** the target instance no longer matches the authoritative inventory or eligibility evidence
- **THEN** the worker does not dispatch the action, pick a replacement, or infer a successful result.

#### Scenario: Profession action is accepted for routing

- **WHEN** transport accepts an item-processing or equipment-enchantment request
- **THEN** the worker awaits matching server evidence for loot, item consumption, or the permanent enchantment before confirming the result.

### Requirement: Bounded profession leveling

A leveling mission SHALL use only an explicitly selected reviewed recipe and SHALL stop at the requested rank, the craft limit, or an unconfirmed result.

#### Scenario: The recipe finishes without confirmed skill progress

- **WHEN** a craft was sent but qualifying inventory and newer skill evidence are not both available
- **THEN** the worker does not silently repeat that craft.
