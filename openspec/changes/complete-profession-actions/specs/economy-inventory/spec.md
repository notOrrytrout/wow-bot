## ADDED Requirements

### Requirement: Bounded profession reagent purchases

The worker SHALL buy craft reagents only under an explicit positive mission budget and only from a verified current nearby vendor listing the exact missing recipe reagent.

#### Scenario: Buying a lot would exceed the shortage or budget

- **WHEN** the available lot is too large, the total exceeds the remaining explicit budget, the vendor is stale, or authoritative money does not cover the purchase
- **THEN** the worker sends no purchase and does not substitute another item or vendor.

#### Scenario: An authorized reagent purchase has no server result

- **WHEN** the worker sends a matching purchase but does not observe the corresponding outcome and inventory gain
- **THEN** the worker does not blindly retry the purchase.
