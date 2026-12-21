## ADDED Requirements

### Requirement: Confirmed nearby quest rewards may take precedence over ordinary quest objectives

The scheduler SHALL use current same-map evidence, actual quest-giver identity, and bounded travel
estimates to prefer short verified turn-ins without automatically redirecting
the bot to a distant or uncertain NPC. Continue to require authoritative
reward evidence. Combat, flight and recovery keep their existing priority.

#### Scenario: A completed quest has a nearby verified giver

- **WHEN** the bot is safe and the nearby quest-specific giver is a better opportunity than ordinary quest work
- **THEN** the existing turn-in path is selected without a per-candidate full route search.
- **AND** decisions and available alternatives can be inspected through diagnostics.
