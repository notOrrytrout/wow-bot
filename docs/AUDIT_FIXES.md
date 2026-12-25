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

## Current lifecycle and data consistency repair

This is a later source repair, distinct from the historical passes and
projection sample on this page. Its scoped offline regression suites were
checked without starting a realm. The integrated workspace checks are
tracked separately; this section makes no new live-behavior or Windows CI
claim.

- [Movement and recovery](MOVEMENT_QUALITY.md#exhausted-routes-and-operational-arrival)
  reuse shared terminal failures, deadlines and matching-corridor invalidation.
  [Local vision](LOCAL_NAVIGATION_VISION.md) can invalidate the affected
  reusable corridor from fresh blockage evidence, not permanently blacklist
  extracted tiles. At this stage, denser bounded MMAP ground support did not
  establish fence or prop clearance, and VMAP supplied only floor evidence.
  Ground steps cannot fall back to elevation-only movement. A subsequent
  change adds a separate bounded static-clearance query; see
  [local navigation vision](LOCAL_NAVIGATION_VISION.md) for its current limits.
- [Quest and maintenance](QUEST_AUTONOMY.md#recovery-policy) distinguish
  unavailable capacity/funds/durability from genuine observations, recover
  from stale negative dialogs, defer failed solo vendor locations, release
  stale loot pressure, and permit a verified immediate item-free reward
  with full bags. None of these changes authorizes speculative sales or
  confirms rewards from local prediction.
- Validated manual movement, cast and talent actions reuse local-first
  ownership fencing before ordered worker notification. Explicit bot enable
  commits only after pause-clear delivery succeeds; worker notifications
  describe committed authority, not a requested transition. Invalid/unknown
  input remains fail-closed.
- [Service lifecycle](../RUNNING.md#normal-startup) now separates current
  transport and engine readiness, allows bounded graceful shutdown, avoids
  startup rewrites of unchanged configuration, and uses atomic explicit
  saves. Required persistent memory must establish a secure, usable backend
  before startup; optional backend failure is explicitly reported as degraded.
  [Windows](WINDOWS.md) has the existing workspace build
  and additional portable runtime tests; its live operator endpoint is
  still Unix-only.
- [Asset and transport data](ASSET_INTEGRITY.md) use the configured VMAP
  root, recognized map filenames, and cache refresh. [Transport routes](TRANSPORT_ROUTES.md)
  rank alternatives at minimum hop count, but still require actual
  grounded and passenger evidence.

### Lifecycle regression follow-up (2026-12-23)

The earlier integrated source audit recorded 1,513 passing offline tests and
10 ignored tests across 23 suites. The following four focused batches were
checked independently, without a realm connection:

| Offline batch | Passed | Failed | Ignored |
| --- | ---: | ---: | ---: |
| Engine regression harness and validation | 509 | 0 | 3 |
| Engine diagnostic receipt lifecycle | 511 | 0 | 3 |
| Proxy ownership and handoff | 24 | 0 | 0 |
| Receipt and operator lifecycle | 20 | 0 | 0 |

Strict workspace Clippy, Rustfmt and diff checks passed for these batches.
The suites overlap; their counts must not be added. A subsequent integrated
workspace run recorded 1,529 passing tests, zero failures and 10 ignored
across 23 suites. That run preceded the subsequent shutdown-accounting fix;
56 focused supervisor tests passed after that fix. The final integrated run
including the shutdown-accounting fix recorded 1,531 passing tests, zero
failures and 10 ignored across 23 suites. Strict workspace Clippy, Rustfmt
and Git diff checks passed. This evidence paragraph was updated after the
code tests; that final adjustment was documentation only.

The corrected regression harness distinguishes a spatial precondition deferral
from actual interaction dispatch. Expired, stale, duplicate or contradictory
acknowledgments cannot mutate the newer diagnostic request. Reported ownership
permission uses the same fail-closed authorization as command handling; a stale
or incorrect handoff cannot clear the player's pause. Shutdown accounting retains
cleanup failures rather than treating process termination alone as success.
These are source and synthetic regression findings, not observed realm outcomes.

A direct successful interaction remains unverified by the deferral fixture.
Actual food classification and recovery, automatically equipping the previously
manually switched weapon, specific quest reward grants, and reported fence
collision remain open evidence gaps. See [Warrior queue evidence](COMBAT_MILESTONE_VERIFICATION.md#warrior-queue-follow-up)
for the separate Heroic Strike timing limitation. Local observations, test
fixtures and transport receipts are not interchangeable with server-confirmed
results.

### Static world relation provenance

Native catalog generation now produces generated-world format 4 with current
required-item and supplemental authored-target coverage. The loaded runtime
uses generated-world relations (format 3 or later) as canonical for quest
item sources, spawn points and turn-ins; older catalogs keep an explicit
legacy source classification. Generated or legacy hints are not live
world evidence. Missing-coverage compatibility for explicit authored tool
or scripted-item targets in format 3 is scoped and labelled advisory;
legacy quest-only guards may deny unsafe generic loot, not grant authority.

The checked-in catalog has not been regenerated in this change set (it remains
format 3). Generating from base SQL/DBC cannot infer bespoke live database
changes without a separately supplied refreshed source snapshot. Existing
inherited definitions/rules retain their declared source provenance; do not
assume regeneration preserves manually edited generated rule records.
The generator and relation fixtures use synthetic inputs, not live data.

At this stage, independent obstacle collision coverage and exploration
objective support remained open. Later static-clearance and geometry-recovery
checks cover supported local assets, not all dynamic or missing geometry.
These offline repairs do not establish that the reported fence crossing or
any prior live stall is fully resolved.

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
