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
position fix or a gameplay outcome. Check `projected_after_dispatch`,
`observed_after_dispatch`, `projected_position`, and `observed_position`.
The current movement/facing semantics and verification status are in
[Facing and movement diagnostics](FACING_AND_MOVEMENT_DIAGNOSTICS.md).

## Code review

At 3804754 and 3fe5424, queue_world_movement in crates/wow-engine/src/lane/engine.rs can cancel an existing planner job. An identical routine search now retains its job, turn state and deadline. A different work item, movement epoch, map or target must pass through the normal scheduling path.

Both revisions have rounded_funnel_points in crates/wow-navigation/src/detour/route.rs. Remove straight intermediate points before rounding. Preserve changes of grade, reversals and vertical transitions. Keep corridor validation and the fallback route. Keep the controller's surface and contact checks. A geometric shortcut across a switchback can cross another floor.

The stationary turn in route_turn.rs uses the shortest arc. It divides the angle evenly across the required intervals. It does not simulate held keys. It does not treat a requested angle as observed server state. Moving routes retain the existing steering interface. A correlated local written-facing receipt may support ordinary combat revalidation, but is not a server confirmation.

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
