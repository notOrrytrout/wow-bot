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

## Second pass

The review of ec0aa15 tested the failure paths separately from the default
suite. The repair distinguishes incomplete inventory from a proven empty bag,
lets eligible quest work hydrate missing definitions before selling, confirms
bag-delivered vendor purchases without repeating them, and bounds vendor waits.
Collection search picks a usable source; exhausted search rings free capacity
without abandoning their attempted evidence. Otherwise-idle healers retry after
authoritative movement, and emergency escape does not consume a mana potion in
place of a needed health item.

The proxy drops late observations from superseded attended connections and
publishes movement predictions outside the movement write lock with the same
ownership/world validity. Headless replies have a deadline. A failed worker
is retired without stopping healthy lanes; the failed lane does not restart
automatically. Worker and supervisor use private protocol version 3. Source startup
checks current worker artifacts, and managed startup waits for actual worker
and listener readiness. CLI capture no longer computes an unused summary on
each poll, navigation warnings are scoped to movements, and the diagnostics
drop counter includes failed configured writers.

### Offline projection sample

Apple M4, arm64 Rust unoptimized test profile with debug symbols off; ten
warmup frames followed by seven runs of 100 unsupported/unchanged frames,
using synthetic Unit objects and no network, worker, logging, or live server.
The medians were 108 µs per frame for 100 objects, 1.12 ms for 1,000, and
4.97 ms for 4,000. These are not release or live measurements. The next
performance target is to detect actionable object changes before rebuilding
the whole view, while preserving a bounded motion refresh and checking replay
equivalence. Synchronous route planning and repeated map tile work also
remain to be profiled.
