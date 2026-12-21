## ADDED Requirements

### Requirement: Facing actions expose a bounded correlated lifecycle

The engine SHALL report facing requests, their outcome, and the action they were preparing.
Do not replace a genuinely pending equivalent request just to restart its
timer. An emergency or newly conflicting action may preempt lower-priority
preparation. Keep the existing one-second fallback threshold.

#### Scenario: An equivalent combat request is reconsidered on a later tick

- **WHEN** an equivalent facing prerequisite is still pending
- **THEN** it keeps its original wait deadline.
- **AND** its terminal diagnostics preserve confirmation, timeout, or cancellation evidence.
