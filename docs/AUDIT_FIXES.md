# Runtime audit repair pass

This pass addresses the actionable defects found in the read-only review of
f8e786d. Fixes share the existing policy, action validation, movement
fences, worker-message, or stock codec paths. No gameplay provider,
Tentacli dependency, server setting, or protection changes are included.

- **Control and startup:** Preserve the active mission and explicit bot-off
  state on a same-character reconnect, clean up failed attended setup,
  make the headless startup cancellable, and use dedicated complete-frame
  readers. Deferred bot loot rechecks the same ownership and world stamp
  before issuing each stage. Route lane controls independently and send
  shutdown outside the normal command queue. The supervisor and worker reject
  incompatible internal protocol versions. Rebuild and deploy them as a
  pair.
- **State and combat:** Clear character-scoped evidence on character
  change. Distinguish unavailable backpack evidence from observed empty
  bags, retain appropriate knowledge on same-character transfer, and
  account for learned and removed spells and cast expiry. Ground NPC
  hostility in observed faction evidence, start survival throttle only
  after send, allow a ready emergency item during critical escape, and
  let assigned healers heal a reachable roster member without an enemy.
- **Professions and vendors:** Match live stock nodes by verified entry
  without guessing display text. Require skill, learned spell and tool
  before searching, and respect recent route failures. Reuse the stock
  item cast encoder and failure correlation. Require current copper or
  quote evidence when buying, and protect quest item drops consistently
  for automatic and explicit inventory operations.
- **Quests and navigation:** Use trusted fallback locations for unresolved
  quest POIs, delay blocked prerequisites without starving later quests,
  and don't let stale route work mask an unrelated stall. Preserve floor
  safety at boarding and disembarkation while allowing ordinary routed
  approaches to a dock.
- **Diagnostics and service:** Pass the configured MMAP directory all the
  way to the worker. Export selected movement in separate route segments,
  reject malformed configured endpoints, and stage and validate both
  binaries before stopping a running service.

## Boundary

This does not convert all route planning to asynchronous work, add a full
character/bridge generation to every legacy observation, or automatically
restart failed workers. It does not perform a live realm test or establish
the cause of any previously reported teleport error.
