# Facing, deadline, and navigation evidence

This page separates the current facing and movement-provenance behavior from
older diagnostic baselines. Use [Movement quality](MOVEMENT_QUALITY.md) for
geometry and route checks and [wowctl](WOWCTL.md#facing-scheduler-and-route-evidence)
for retained evidence commands.

Manual same-timestamp landing handling is a narrow exception for an exact
later-written player FallLand receipt within the current bridge and
ownership scope. The private worker protocol is version 16. The receipt
is a player prediction, not an authoritative server landing; all ordinary
movement timestamps and server-correction fences retain their previous
checks. See [manual control during a route](MOVEMENT_QUALITY.md#manual-control-during-a-route).

## Current facing and movement provenance

The code keeps the existing shared spatial validator, reducer, and navigation
controller. It does not require a new server echo or change server movement
rules. In the inspected movement path of the matching AzerothCore source
revision `8d145b2159b6`, ordinary movement (including a facing request)
updates the mover's server-side position
and orientation, then relays the movement to nearby clients excluding the
originating session. A routine self-echo is therefore not expected. Login,
teleports, and other server-driven updates can still provide genuine pose
evidence. Custom alternate server paths are not exhaustively verified. A
missing confirmation is not proof that the server rejected a turn.

### Operational pose and inbound evidence

A successful local movement write is forwarded through the existing fenced
observation pipeline as [`LocalMovementPrediction`](../crates/wow-state/src/observation.rs).
Sources are `bot_prediction`,
`player_prediction`, and `proxy_prediction`. The [configured-session actor](../crates/wow-proxy/src/configured_session/actor.rs)
checks the ownership, movement and world fences before forwarding; the
[worker](../crates/wow-engine/src/lane/engine.rs) rechecks the active
mover, current ownership/epoch, compatible map/pose, and ordering. The shared
[reducer](../crates/wow-state/src/reducer.rs) retains the operational pose and
its provenance for route progression
and action validation. Inbound server corrections take precedence; local
predictions cannot manufacture mover, quest, inventory, or other gameplay
authority. Missing/legacy pose provenance is `unknown`; `server` identifies
an inbound server-derived pose, not necessarily an echo of a particular write.

A successfully written bot turn produces a distinct `FacingWritten` receipt
inside the fenced local envelope. This is not reduced into authoritative pose.
For eligible stationary-player combat, the worker matches the write to the
action, mover, target and current ownership, then revalidates the attack or
cast. An eligible solo quest interaction can also use its own exact write:
the original command, stationary pose and quest prerequisites must still
match. A receipt for another command or a controlled mover is not enough.
Neither path turns a local heading into server confirmation.

Facing terminal outcomes are deliberately separate:

| Outcome | Meaning |
| --- | --- |
| `observed` | A genuine inbound server-derived orientation sample matched the mover and tolerance. It is not proof that a particular command caused the heading. |
| `written_fallback` | An exact successful local turn write allowed the original eligible command to be checked again; `local_write_received` is true and `authoritatively_confirmed` is false. |
| `cancelled` | The prerequisite was invalidated or superseded; no confirmation is implied. |

A matching stationary inbound heading can wake the scheduler. Without a
qualifying observation or exact eligible write, the quest command does not
run. Other eligible work need not wait for a timer. A late write can settle
the matching physical turn without restoring stale quest authority. The
watchdog records a written fallback as `Answered`, not confirmed progress.
Its bounded diagnostic history keeps recent outcomes for two minutes and
evicts older keys when it reaches 64 entries. This measures failure recency;
it does not make a deferred action eligible again.

An ordinary checked-horizon contact may require a distinct exact residual
movement. The dispatch and confirmation diagnostics are local operational
contact evidence, not semantic arrival. A correlated positive receipt and
new accepted pose must match the current revision/contact; an independent
correction cannot grant credit for a stale residual. A prepared continuation
is checked again from actual contact. The same distinction applies to an
intermediate surface transition: a skipped or unconfirmed waypoint cannot
establish a protected floor crossing.

### Reading the current evidence

- Facing records include `orientation_samples.total` for server samples,
  `orientation_samples.local_predictions` for local samples, `local_write_received`,
  `authoritatively_confirmed`, `orientation_evidence`, and `outcome`. The current
  `observation_scope` is `server_samples_only`. The timestamp/age of every
  upstream orientation sample is not independently proven; `stale_samples`
  remains null when unavailable.
- Movement lifecycle records retain separate planned, selected, dispatched,
  transport, `projected`, `observed`, and arrival evidence. `projected_after_dispatch`
  records local operational pose evidence since dispatch; `observed_after_dispatch`
  requires genuine inbound active-mover evidence. `projected_position` and
  `observed_position` are reported separately. Movement progress and arrival
  include `provenance`; the source also identifies player or controlled mover.
  A local route arrival can advance scheduling and revalidation, but cannot
  certify server arrival or award a quest objective.
- The CLI `facing_written_fallbacks` count is separate from `facing_confirmations`,
  `facing_cancellations`, and the historical `facing_timeouts` count. Older
  records may contain `timeout_fallback`; it does not authorize a current
  command. History without provenance cannot
  be retroactively relabelled. Use the recorded build identity and quality fields
  before comparing runs.

## Verification status

- **Facing receipt change (`11d3675`):** a bounded approved private-realm trial
  recorded three `written_fallback` outcomes (150, 188, and 247 ms), with no
  one-second facing timeouts and no authoritative orientation confirmations.
  Two subsequent spells were server-confirmed finished. One case reproduced an
  unchanged, outside-tolerance orientation sample. This supports the behavior
  change for those attempts, not an independent proof of exact server heading
  or a general latency benchmark.
- **Movement provenance change (`a4af935`):** verified offline only, including
  source-preserving wire roundtrip, proxy world/ownership/movement fencing,
  stale and wrong-mover rejection, local-player continuity, server correction
  precedence, genuine quest-facing confirmation, state reduction, and CLI
  evidence. The affected unit/adapter suites (749 passed) and CLI unit/diagnostic
  fixtures (84 passed) totaled 833 unique passing tests, zero failures, and four
  ignored tests. Strict workspace/all-target Clippy with warnings denied,
  Rustfmt, and whitespace checks also passed. The engine suite was rerun after
  the final watchdog adjustment. This was not a complete workspace test run.
  The trial and offline checks used the working checkout with unrelated
  pre-existing local changes retained, rather than a pristine checkout.
- **Pending:** live verification of `a4af935` with matching rebuilt supervisor,
  worker, and CLI on the approved test realm. See [Testing](TESTING.md#movement-provenance-regression-checks)
  for the reproducible offline checks and the separate live acceptance checklist.

## Historical diagnostic baselines

The remaining sections describe earlier diagnostic-only passes and their
recorded limits. Statements about unchanged timing, proxy behavior, and absence
of live validation apply to those baselines, not to the later revisions above.

### Offline geometry fixture

The c6c8f65 session contained two combat ground approaches with three
rejections apiece. The recorded local probes changed surfaces by about
6.4–6.5 yards. Both paths repro at their original geometry, rejecting all
six unsafe proposals with the normal controller. The fixture includes the
46 preceding selected steps to reconstruct the route cursor without forcing
an artificial starting state. Existing quest 380 behavior is checked separately.

Combat approaches already use the same navigation controller and bounded
alternate candidates during route planning. A locally rejected step is not
a movement command. After the existing failure limit, the combat target is
deferred; a new recovery event records that decision. The quest-search
detour cannot serve as a drop-in combat detour: melee and ranged approaches
must retain live target and range/visibility requirements at arrival. That
behavior was not changed in this pass.

### What orientation evidence means

The earlier worker could classify only the projected orientation observations
it received; it did not retain the distinction now provided by movement
provenance. A missing usable observation was not proof that the server sent no
packet. Sample age was unknown when no upstream timestamp or revision proved
it. Summaries were per request, bounded, and separate from the eventual
transport result and later gameplay outcome. These older records cannot supply
the newer source classification.

### Offline timing and cost

The mission interval is 250 ms. That is consistent with the roughly 50–250 ms
overruns in the saved facing report, but does not prove what woke the worker
for any historic event. New expiry records tag the actual loop branch and
measure overshoot when an existing gate is serviced. They cover facing,
quest combat cycles, and the tracked quest loot waits; other gates are not
inferred from silence.

An optimized isolated benchmark timed the orientation predicate with and
without the fixed-size sample counters. The medians were 2.52 and 5.03
nanoseconds per observation respectively (nine paired runs, one million
iterations each). This measures the predicate plus counters, not the full
game loop, diagnostic writes, or live CPU. That historical predicate measurement
did not include a standalone diagnostic record for a projected observation.

### Survival and Recovery baseline

On the `8dd6a7c` baseline the offline scope is limited to verifying movement
correctness: local geometry enforces the existing checks, and a synthetic
worker replay distinguishes a transport acknowledgment, the inactive player
pose, and a fresh active-mover observation. The acknowledgment and inactive
pose cannot establish active-mover arrival. The worker can only validate the
position samples available to it; the retained runs are not a continuous,
independent authoritative server trajectory. No cause is attributed to the
unresolved live server alert, and no movement timing, geometry validation,
proxy, or protection settings were changed.

### Movement lifecycle and watchdog

Baseline: `a54f49a` (keep `8dd6a7c` for quest comparisons). The worker emits
bounded ordinary-movement records: planned destination, first selected point,
first enqueued command, its matching transport receipt, first newer active
mover observation after dispatch, and arrival in the existing reach envelope.
These are separate facts. The selected and dispatched sample need not be the
same action if an earlier selection never dispatched. A newer worker position
sample does not prove that one particular command caused it. The movement ID
and epoch identify the observed worker operation, not a server-side action.
The local geometry probes describe terrain support; they are not a substitute
for authoritative position. Movement cadence, collision policy, route ownership,
proxy behavior and server safeguards are unchanged.

Synthetic map coverage includes flat and sloped paths, a connected switchback
around an impassable gap, and three disconnected overlapping surfaces.
Local real-map tunnel/approach, seam and Frostmane checks remain separate.
This does not validate the visual appearance from another client, all bridge
or cave entrances in the real world, or the live server discrepancy.

The shared watchdog is observation-only, uses at most 64 keys per lane,
and forgets inactive entries after two minutes or on mission/session reset.
It records one warning on the third matching terminal failure, and one
recovery notice if corresponding authoritative evidence subsequently arrives.
The elapsed interval begins at the first counted terminal failure. A timeout,
an incomplete quest response, a transport enqueue or a retry does not prove
progress. A matched actionable giver response, inventory gain or the appropriate
bot-owned loot closure, confirmed target facing, or a fresh observed movement
arrival can end the corresponding failure streak. Movement keys use a rounded
destination and purpose, so they represent a local cohort, not a unique route.
Existing retry and safety policy alone decide whether to defer or replan.


### Confirmed turn wake

Arrival with a retained interaction already starts the facing step during the
same movement tick. For tracked quest interactions, a fresh matching
stationary player heading now wakes the normal lane scheduler immediately
instead of waiting for its next 250 ms mission tick. Mover identity, command
authority, and range are still checked. No live latency was measured for that
baseline, and its ordinary facing timeout was not shortened. The later written-combat fallback and provenance changes
are described under [current behavior](#current-facing-and-movement-provenance).
