## ADDED Requirements

### Requirement: Observed gathering entries do not require a display name

A configured stock gathering mission SHALL bind known resource names to
reviewed entry IDs and use matching observed live entries, even when display
names are missing or localized.

#### Scenario: A visible eligible node has no display name

- **WHEN** its observed entry matches the reviewed mission resource and current capability and readiness are confirmed
- **THEN** lack of display-name evidence alone does not block a normal gathering action.
