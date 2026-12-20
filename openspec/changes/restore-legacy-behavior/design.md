# Design

- Distinguish exploration movement from trusted-hint movement. Preserve existing cave navigation contracts and mission ownership.
- Use existing route planning, environmental validation and typed movement APIs. Share segment exposure geometry between safety and exploration.
- Preserve escape selection, adding route/step threat validation and per-exit cooldown, rather than introducing a second planner.
- Publish bounded transition and snapshot fields through current lane-scoped diagnostics. Do not open memory storage from the CLI.
- Preserve the existing local class trainer preference. Cross-map detours require recent observed trainer evidence, a short validated transport sequence, confirmed out-of-combat state, and normal authority and movement validation.
