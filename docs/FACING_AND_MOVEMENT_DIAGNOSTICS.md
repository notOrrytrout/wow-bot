# Facing, deadline, and navigation evidence

This pass is diagnostic only. It does not change movement pacing, policy,
collision thresholds, facing validation, fallback timing, the proxy, or
server configuration. No live verification was performed.

## Offline geometry fixture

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

## What orientation evidence means

The worker can classify only projected orientation observations that it
receives. A missing usable observation is not proof that the server sent no
packet. A stale sample count is unknown when no upstream sample timestamp or
revision proves its age. Summaries are per request, bounded, and separate
from the action's eventual transport result and any later gameplay outcome.

## Offline timing and cost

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
game loop, diagnostic writes, or live CPU. No projected observation is
written as a standalone diagnostic event.

## Survival and Recovery baseline

On the `8dd6a7c` baseline the offline scope is limited to verifying movement
correctness: local geometry enforces the existing checks, and a synthetic
worker replay distinguishes a transport acknowledgment, the inactive player
pose, and a fresh active-mover observation. The acknowledgment and inactive
pose cannot establish active-mover arrival. The worker can only validate the
position samples available to it; the retained runs are not a continuous,
independent authoritative server trajectory. No cause is attributed to the
unresolved live server alert, and no movement timing, geometry validation,
proxy, or protection settings were changed.

## Movement lifecycle and watchdog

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


## Confirmed turn wake

Arrival with a retained interaction already starts the facing step during the
same movement tick. For tracked quest interactions, a fresh matching
stationary player heading now wakes the normal lane scheduler immediately
instead of waiting for its next 250 ms mission tick. Mover identity, command
authority, and range are still checked. No live latency was measured, and
the ordinary facing timeout was not shortened.
