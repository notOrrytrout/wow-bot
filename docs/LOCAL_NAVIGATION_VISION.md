# Local navigation vision

The worker uses deterministic local MMAP geometry, not screenshots or an AI
image model. While an ordinary grounded movement is owned by the worker, it
samples a 100-degree fan in the direction of the current route waypoint: five
rows, ten columns, up to ten yards. Each lane requests at most one off-lane
scan at a time and at most one every 200 ms. The ten-frame history shares the
navigation layer's freshness rules (one second, three yards, 30 degrees).
A movement, route, ownership, permission, or map change invalidates old
observations. A replayed player pose does not refresh the sensor.

A cell reports clear ground, verified missing local ground, unsafe vertical
difference, unknown geometry, or occlusion. Missing tiles, uncertain stacked
floors and unavailable evidence do not count as verified obstacles. The
existing short movement-segment and ground-contact checks remain authoritative.
The vision fan does not establish collision for dynamic objects or the position
of a moving transport deck.

## Route recovery

Vision may suggest one bounded route repair per owned movement after two
distinct fresh, verified near-center blockages and a real blocked movement
step or observed progress stall. A progressing route or running planning job
is never interrupted by the advisory sensor. A confirmed side opening is a
candidate waypoint only: the existing grounded route planner must validate
both legs to the original destination. All normal route installation, risk,
step, ownership and time-budget checks remain in force. Missing or invalid
openings fall back to ordinary checked planning rather than direct movement.
There is a three-second repair cooldown across route replacements.

The navigation diagnostic snapshot includes the local vision fan, forward and
side clearances, drop and verified blockage flags, and any suggested opening.
A `local_vision_route_repair` event records a repair request and
`movement_route_requested` includes the candidate waypoint. Code regressions
cover fresh/stale observations, unknown and blocked tiles, floor ambiguity,
side openings, progressing routes, and a bounded checked replan that preserves
the original destination.
