# Movement quality checks

Use a single lane and run. Use the retained navigation records. Increase the limit if a route starts before the first row.

```sh
for view in quality transitions turns terrain interruptions
do
  wowctl --offline --home "$WOW_BOT_HOME" --lane 4 movement "$view" --limit 10000 --json
done
```

- **Quality** counts records in the window. Zero recorded stop requests can mean the build did not record stops. An empty input gives null.
- **Transitions** shows route installations and time between selected steps when the movement ID changes. A gap can include combat, interaction or planning.
- **Turns** shows requested stationary headings in radians and signed step direction changes in degrees. Check both horizontal distances before classifying a reversal.
- **Terrain** separates start height, route surface height, contact height and requested height after the step limit. Missing samples stay null. Use movement explain to check subsequent position observations.
- **Interruptions** includes recovery, rejected steps, stale routes and stop requests with reasons. Several records can describe one incident. A normal arrival can request a stop.

A request does not establish dispatch or arrival. Do not infer stationary time from two selection times.

Use `movement reconciliation`, `movement continuity`, and `movement explain <id>`
to distinguish the planned point, transport receipt, local `projected` pose
and genuine inbound `observed` pose. Movement progress has `provenance`:
`server`, `bot_prediction`, `player_prediction`, `proxy_prediction`, or `unknown`.
Local projection advances operational movement; it does not prove a server
position fix or a gameplay outcome. Ordinary static-obstruction recovery uses
the same fenced operational pose after one checked short step: the matching
accepted transport receipt and newer exact BotPrediction can release the
old route for a new checked plan. A receipt or client visual alone cannot
release it. A newer contradictory server observation, ownership change or
rejected transport cancels the attempt. The exceptional departure from a
missing MMAP origin still requires a real server-observed landing. Check `projected_after_dispatch`,
`observed_after_dispatch`, `projected_position`, and `observed_position`.
The current movement/facing semantics and verification status are in
[Facing and movement diagnostics](FACING_AND_MOVEMENT_DIAGNOSTICS.md).

## Travel preparation and interruptions

The same owned movement admission prepares optional travel abilities for
eligible long, same-map, grounded solo travel. It covers ordinary quest search,
quest-giver and turn-in approaches, and eligible service routes. The worker
checks the current owner, life and combat state, known ability and readiness,
complete aura evidence, stationary ground support, and existing permissions.
Manual control, combat/recovery, group and passenger work do not start this
preparation. Existing configuration thresholds and the automatic-mount switch
still apply; automatic mounting remains disabled by default.

Travel Form or Ghost Wolf precedes a known ready mount. The deployed realm
mount catalog contains only reviewed, fixed-speed ground mounts with verified
acquisition prerequisites. Level and observed Riding rank are required:
for example, ordinary horses require level 20 / rank 75 and the reviewed
swift horses require level 40 / rank 150. The higher verified eligible
ground speed wins within the mount category. Dynamic/scripted or unmatched
spell metadata is unknown; do not infer speed from a spell ID. The known
bespoke Travel Form (783) grant is not a mount acquisition or riding rule.
It can use the travel readiness path on a non-druid who authoritatively knows
783. All ordinary spell checks and final cost calculation still apply;
unknown or nonzero cost is not waived. The separate ordinary spell class
gate is unchanged.

Outdoor evidence comes from the existing MAPS area and VMAP WMO floor caches,
not map ID or ground support alone. The source-hashed, deployed DBC tables
supply terrain flags and WMO group overrides. The same bounded vision request
records local static evidence, origin and asset identities. Indoor or unknown
(including missing/stale/ambiguous coverage) falls back to checked walking.
A nearby unresolved dynamic object can prevent an outdoor decision. This is
local static WMO/terrain evidence, not the server's full dynamic/phase-aware
outdoors result; server spell validation and correlated indoor rejection
remain in force. The worker validates the generated DBC source hashes at
startup against the resolved DBC directory and retires evidence if those
files change. Missing or unmatched metadata does not authorize travel casts.

One accepted outbound cast at a time can wait for up to five seconds for an
actual aura or nonzero mount display. A transport receipt or cast-finish
message alone is not activation. A correlated rejection can select a different
eligible ability; at most two distinct attempts belong to one movement. A
timeout, unavailable geometry or rejected local dispatch falls back to ordinary
checked travel. An `ONLY_OUTDOORS` rejection suppresses that spell in the
observed local three-dimensional region (eight yards) for up to 120 seconds.
Session and owner changes invalidate the preparation; a cast already routed
cannot be recalled. Arrival retains the existing on-foot gate. For known form-capable characters
or observed travel-form cleanup, an incomplete empty aura map is not evidence
that the form is absent.

The existing additive travel section in the spell catalog records the narrow
deployed realm acquisition export hash, date, and actual DBC hashes. The
`wowctl generate spell-catalog --dbc-dir PATH --base-catalog PATH
--mount-requirements PATH --output PATH` mode updates this section without
regenerating unrelated catalog records. The Python generator accepts the same
inputs. The export contains numeric item/trainer acquisition rows and riding
trainer rows only, not credentials or character records. The saved auto-mount
configuration is not changed by this generator.

The lane remains the single action owner. New authoritative life, harmful
area-effect, direct-threat and urgent-inventory observations can wake the same
mission scheduler before its next 250 ms tick; movement retains its 100 ms
cadence. The current mission guards decide whether to interrupt movement.
Optional foreground movement, heading and travel casts do not wait on a full
outbound queue. They are not credited as dispatched when admission fails.
Recovery stops and other non-replaceable actions retain their existing
transport delivery semantics. This is not a guarantee against all transport
or observation-queue latency. Route and vision calculation remain bounded
background work; neither sends gameplay commands.

Use the retained `background_priority_wake`, `foreground_action_backpressure`,
`travel_cast_rejected`, `travel_activation_observed`, `travel_activation_timeout`
and `scheduler_handler_slow` records to distinguish decision evidence from
server results. A slow-handler record measures elapsed handler time, not the
server's reaction time. The historical scheduler deadline reports continue to
show observed deadline overshoot. Live movement and activation require separate
verification on the approved test environment.

## Code review

At 3804754 and 3fe5424, queue_world_movement in crates/wow-engine/src/lane/engine.rs can cancel an existing planner job. An identical routine search now retains its job, turn state and deadline. A different work item, movement epoch, map or target must pass through the normal scheduling path.

Both revisions have rounded_funnel_points in crates/wow-navigation/src/detour/route.rs. Remove straight intermediate points before rounding. Preserve changes of grade, reversals and vertical transitions. Keep corridor validation and the fallback route. Keep the controller's surface and contact checks. A geometric shortcut across a switchback can cross another floor.

The stationary turn in route_turn.rs uses the shortest arc. It divides the angle evenly across the required intervals. It does not simulate held keys. It does not treat a requested angle as observed server state. Moving routes retain the existing steering interface. A correlated local written-facing receipt may support ordinary combat revalidation, but is not a server confirmation.

## Checked ground horizons and attached movement

Ordinary ground movement executes checked horizons of at most ten yards;
shorter positive strips are valid. A future continuation may be prepared
under the existing single worker budget while the actor still traverses a
valid strip. At the actual seam a current exact support, static clearance,
risk and history check is required. Exact terminal and distinct intermediate
surface-transition contacts use the typed checked-contact policy, including
bounded receipt-correlated residual movement when applicable. Legacy route
and semantic arrival ranges are unchanged. A candidate that returns to its
own earlier same-floor contact can be rejected before any actual movement.

For a stationary zero-positive static obstruction, normal alternatives and
admissible typed separation retain priority. A bounded search may admit a
strict short departure and independently checked nonreturning onward segment,
even if its first motion is away from the goal. After those nonreversing
options are exhausted, the exact current zero-positive static witness may
permit one necessary reversing step only with two independently strict
nonreturning, nonreversing prepared successor strips. No earlier visited
region, failed edge or self-loop is authorized; current assets, risk,
history, ownership and receipt-backed actual seams remain checked. No
unchecked raw tail is used. Only complete scoped attempt evidence suppresses
equivalent recovery. See [local navigation vision](LOCAL_NAVIGATION_VISION.md).

The proxy writes START_FORWARD when forward motion begins, HEARTBEAT while
forward motion remains active, and STOP when required. Successfully written
movement updates the fenced operational flags, not server authority. For the
attached client, the separate visual projection sends bounded synthetic
movement splines and leaves input windows for manual takeover. This can
produce visual pauses even with continuous upstream heartbeats. The client
animation and input latency require attended verification; upstream cadence
alone does not prove smooth rendering. Explicit player movement invalidates
queued bot visuals.

### Cast occupancy and route execution

Current own cast/channel evidence and scoped known noninstant pending
response evidence now prevent ordinary movement and facing commands. Existing
ordinary checked routes are held for revalidation, not automatically stopped
or discarded. Casting does not create a separate movement retry delay.
Authorized recovery purposes, operator control and STOP remain separate.
See [own cast occupancy](QUEST_AUTONOMY.md#own-cast-occupancy) for the exact
scope and limitations. This does not change the client visual projection or
fix the independently observed cave approach failure.

## Exhausted routes and operational arrival

An accepted route can run out of steps at a projected or cached route endpoint
before the current active-mover operational pose reaches the owned destination.
The lane does not count that as operational arrival or run the queued
interaction. It discards the route and replans once from the current pose,
keeping the movement ID and operation deadline. For an exhausted intermediate detour, the replan targets
the original goal. A second no-step result stops and releases the move as
unconfirmed, with the existing search backoff or attack deferral as applicable.

Look for `movement_recovery` with reason `route_without_step_before_arrival`
and outcome `replan` or `route_released`. The attack approach keeps its own
reason and target deferral. Turn-in routes around observed danger keep their
existing fail-closed handling; their summary distinguishes a planning
deadline, cancellation, and an exhausted candidate batch. Reaching the
interaction envelope establishes an operational arrival; only genuine inbound
pose evidence is eligible for server-confirmed movement progress. Quest
acceptance, credit, and rewards remain separate server-derived outcomes.

For supported travel purposes, three genuine terminal navigation failures
(after existing bounded alternate/vision checks) now share the normal
stop, release and matching-corridor invalidation path. This includes escape,
corpse, service, search and grounded combat approaches. The next retry must
plan from current valid evidence; the abandoned corridor is not reused.
Purpose-specific cooldowns and corpse recovery remain distinct, and transient
planner waits are not counted as terminal geometry failures. A route awaiting a
missing mover pose also respects its operation deadline; releasing expired work
does not invent a pose or permit movement. Existing passenger and server-held
transfer waits remain fail-closed. A fresh validated server movement-state
correction can update landing evidence at the same position; local projection
or a stale observation cannot clear the landing hold.

See [local navigation vision](LOCAL_NAVIGATION_VISION.md#route-recovery) for
the temporary matching-corridor invalidation and sampled support limits.

The offline tests use a synthetic accepted route and lane state, without
starting a realm or a worker. Run `cargo test --offline --locked -p wow-navigation
accepted_route_can_run_out_of_steps_before_the_owned_destination` and
`cargo test --offline --locked -p wow-engine step_free`. Run the turn-in
diagnostic fixture with `cargo test --offline --locked -p wow-engine
turn_in_route_summary_distinguishes_interruption_from_exhaustion`.

## Historical offline verification

Compared with 3fe5424, source through 681dc92 passed the following checks.
For the later movement provenance changes, see the separate
[current verification status](FACING_AND_MOVEMENT_DIAGNOSTICS.md#verification-status).

- cargo test --workspace --locked --no-fail-fast passed 941 tests. Local socket fixtures require Unix socket access.
- python3 -m unittest discover -s tools/tests passed 48 tests.
- With WOW_TEST_DATA set to the map data root, cargo test --locked -p wow-engine -p wow-navigation -- --ignored --skip facing_counter_overhead_sample passed eight checks. They cover quests 380 and 2160, tunnel height, Jarven stairs, portal zigzags, six unsafe floor attempts, Frostmane and tile seams.
- cargo test --release --locked -p wow-navigation -- --ignored passed all six navigation checks with the same data.
- cargo test --release --locked -p wow-tentacli-adapter optimized_projection_replay -- --ignored passed.
- Formatting, workspace checks and release builds passed. Clippy reported warnings.

A historical sample of 755 selected steps had a 400 ms gap across two movement IDs. Within one approach, the planned heading changed 158.6 degrees in 103 ms. The horizontal step lengths were 0.68 and 0.71 yards. This sample predates the changes. It does not establish whether the route required the reversal.

## Later observer test

Use the approved private realm after separate startup approval. Record the same route from another character on each build. Compare first movement after login, straight motion, corners, reversals, slopes, NPC arrival, combat interruption and a blocked route. Match visible pauses to stop requests, local projected poses, and genuine
inbound positions separately. Record missing own-facing echoes as unknown,
not failure or confirmation. Record server alerts separately. Keep collision
and floor checks active. The provenance follow-up still requires this approved
live check; see [Testing](TESTING.md#movement-provenance-regression-checks).

## Capture cost

The synthetic Test4 profile used 83 records per second. Three 30-second runs per binary gave matching capture data and quality results. Median CLI CPU time increased from 143.4 to 192.7 ms. Other builds ran during the comparison. A separate alternating check with four 3-second runs per binary gave matching digests and medians of 29.4 and 31.4 ms. The reference was the pre-existing release binary. Repeat with isolated builds before attributing the difference to a specific change. These figures exclude the worker and supervisor.


## Manual control during a route

A validated manual takeover still fences queued bot movement. During that
existing player-owned interval, a validated heartbeat with a held direction
keeps the idle grace alive even if a wall or obstruction prevents any
displacement. A neutral heartbeat cannot extend the grace by itself, and
passive feedback never takes movement away from an active bot. The two-second
idle interval starts from the last recognized manual activity.

The proxy filters only exact valid client-to-server AFK chat (subtype 23)
and ordinary sit (stand-state value 1) requests under the current attended
bot owner, selected player/world and writer fence. These packets do not
signal manual takeover while bot-owned. Temporary or explicit manual control
passes them through; take manual control first for deliberate AFK or sit.
Stand and other posture requests, bot-issued typed posture/rest and genuine
server-to-client state updates retain their existing handling. The protocol
does not distinguish automatic idle sit from an explicit sit packet under
the same bot ownership. A previous attached capture showed stand feedback,
not an automatic sit request; live auto-sit behavior remains unverified.

An airborne manual hold also requires valid landing evidence. The proxy
now recognizes an explicit later successfully written FallLand packet with
the same client timestamp only when the prior falling write and landing
have the same current writer, character, map, world, owner and epoch, with
strictly ordered packet sequences. A same-tick server correction defeats
that local evidence. The worker accepts the typed receipt only against the
matching current falling player-prediction pose and lane hold, not an
independent server correction, unrelated or duplicate movement. It does not
alter the client timestamp, grant authority to general equal-time samples,
or clear a bot route's separate server landing gate. After a valid landing,
the normal two-second idle policy applies; later recognized manual activity
extends that interval. This uses private worker protocol 14. The regression
tests model the captured timestamp ordering; live return timing is still
to be verified.

The attended visual projection is unchanged by the manual return fix.
A captured session recorded 155 ms synthetic one-point movement splines
with a median 200 ms interval (45 ms stationary gap), and faster short
turn splines. The upstream forward heartbeat interval was about 100 ms.
These are local packet/projection observations, not proof of the rendered
animation or its cause. Smooth client gait and held-key takeover need a
separate attended verification; do not treat the landing fix as a visual
scooting correction.
