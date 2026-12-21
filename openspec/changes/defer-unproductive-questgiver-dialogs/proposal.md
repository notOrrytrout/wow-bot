# Defer unproductive questgiver dialogs

## Why

The Test4 trace from 9d58abd contains 88 scheduler opens of the same giver in
roughly 100 seconds. The server answered 87 times with required items not yet
complete for quest 6395. The active journal also reported 6395 incomplete.
The former response timeout did not occur; acquisition reopened the NPC after
a valid but unproductive direct dialog.

## Scope

Recognize non-actionable replies for acquisition scheduling and let other
quest work continue. Preserve real offers, reward validation, and the
existing game protocol, proxy, and movement cadence.
