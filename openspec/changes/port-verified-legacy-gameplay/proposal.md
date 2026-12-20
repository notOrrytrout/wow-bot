# Port verified legacy gameplay through the current proxy

## Why

The first restoration preserved the proxy unchanged. This follow-up adds the narrow typed gameplay actions required by verified legacy behavior, without expanding generic dispatch.

## What Changes

- Use existing observation, validation, ownership and dispatch for self-resurrection, pet recall, Frostmane Hold exploration and ordinary fishing.
- Require server evidence for readiness and completion. Keep generic resource gathering disabled until its lock-specific requirements can be validated.

## Impact

Combat recovery, questing, gathering, world observation and typed gameplay dispatch. No changes to authentication, relay security or server code. Offline verification does not establish live realm results.
