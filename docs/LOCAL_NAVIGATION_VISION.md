# Local navigation vision

The worker uses deterministic local MMAP geometry, not screenshots or an AI
image model. While an ordinary grounded movement is owned by the worker, it
samples a 180-degree forward fan in the direction of the current route waypoint:
twenty rows, eighteen columns, up to forty yards. The original two-yard radial
and ten-degree angular spacing is retained; 361 bounded observations include
the origin. The outermost cell centers are 39 yards and ±85 degrees, with
clearance measured to the nominal 40-yard cell boundary. Each lane requests at
most one off-lane scan at a time and at most one every 200 ms. The ten-frame history shares the
navigation layer's freshness rules (one second, three yards, 30 degrees).
A movement, route, ownership, permission, or map change invalidates old
observations. A replayed player pose does not refresh the sensor. The origin of each frame
retains its pose provenance (server, prediction or unknown). A prediction is
not confirmation of server movement; a later server observation does not
change the provenance of an earlier sampled origin.

A cell reports clear ground, verified missing local ground, unsafe vertical
difference, unknown geometry, or occlusion. Missing tiles, uncertain stacked
floors and unavailable evidence do not count as verified obstacles. The
existing short movement-segment and ground-contact checks remain authoritative.
Near-field cells also carry separate static VMAP body-clearance observations.
The controller uses the same bounded swept-body query for vision and executed
steps. It checks actual M2/WMO triangles, including tilted placements, with
the loaded MMAP agent radius, height and grade. It does not establish collision
for dynamic objects or the position of a moving transport deck. Executed
routed ground steps require MMAP support, bounded denser indexed probes,
legal grade and verified static clearance (or continuously separating
contact). Shortened steps sample contact at the final XY. The exact sample budget supports a maximum 7.5-yard
three-dimensional segment at quarter-yard spacing, including its midpoint.
Terrain elevation alone is not a clearance test. A rejected ground step due
to blocked, unavailable, unknown, stale or discontinuous geometry requests
cessation of previously owned motion once per contiguous rejection sequence.
Only a verified blocked step can wait for advisory vision confirmation; the
stop request does not prove that the server stopped movement.
Ground-support diagnostics retain `sampled_navmesh_support_only` coverage.
The independent `static_clearance` result is clear, separating, blocked or
unknown; `static_blocker` identifies a verified intersecting model. A missing,
malformed, stale or unsupported VMAP asset that intersects the swept bounds
is unknown. An unrelated missing model does not invalidate a local query.
Large models retain their parsed VMAP groups and derived triangle bounds;
the local query examines only intersecting groups, not the entire model.
Non-tiled global VMAP geometry is not supported by this query. A sampled
support surface alone does not prove physical clearance, and the body shape
uses the baked MMAP agent, not a server-confirmed character collision shape. The first ten yards retain their local action
semantics; farther cells provide a preview and can only break ties among
already supported near openings. Wider coverage does not make clear samples
permission to move, and distant geometry may still be occluded or unavailable.

## Route assessment

The sensor can compare an ordinary route and an alternate candidate with the
same fresh fan. It checks at most five points at one, three, five, seven and
nine yards along the path prefix, using existing nearby fan cells. This is
an advisory comparison, not exact segment validation. Samples outside the
near fan, repeated cells, uncertain geometry and incompatible floors report
unknown support. A candidate can rank ahead of another only with equally
long comparable prefixes, at least as much ground support, improved support
or static evidence, and no increase in blocked or unsafe-elevation samples. Ties retain the original candidate.
Side openings rank by near-field support first and distant preview only as a
tie-break. At most four existing side openings can be ranked. The planner
must still validate the complete candidate route. Normal admission evaluates
its ordinary route first. Only a fresh fan with adverse near support may
propose one optional side route; the same candidate checks apply to both.
Expired evidence, ties, or an invalid alternate retain the validated ordinary
route unless the movement itself is cancelled or its shared deadline expires.
The first ordinary admission can wait for an already-pending fresh scan for
at most one 200 ms interval, without changing the movement deadline. Recovery,
group following and retries do not wait for optional evidence. No new scan or
tile load is necessary for the route-prefix comparison.

## Route recovery

Vision may suggest one bounded route repair per owned movement after two
distinct fresh, verified near-center blockages and a real blocked movement
step or operational progress stall. A progressing route or running planning job
is never interrupted by the advisory sensor. An exact static collision can
request repair immediately if the latest fresh frame identifies a connected
opening with verified static clearance. Unknown clearance does not qualify.
The existing cooldown and ownership checks still apply. A checked recovery
route can turn the stopped character toward its first exact validated segment
before movement resumes. A confirmed side opening is a
candidate waypoint only: the existing grounded route planner must validate
both legs to the original destination. When fresh near blockage qualifies for
repair, the worker invalidates only the matching installed reusable corridor
before replanning. It does not alter extracted data or permanently blacklist
the whole map tile. The blockage evidence remains subject to the same
freshness, route and ownership fences. All normal route installation, risk,
step, ownership and time-budget checks remain in force. Missing or invalid
openings fall back to ordinary checked planning rather than direct movement.
There is a three-second repair cooldown across route replacements.

Route admission checks dense connected-surface grade against the baked MMAP
agent limit. It can check a bounded number of alternative corridors without
a persistent geometry blacklist. An exact static collision can permit a
smaller step in the same route direction only after a complete new support,
grade and body-clearance check. A low WMO floor departure uses verified
supporting faces at the sampled foot positions. Non-supporting faces remain
obstacles. These checks do not establish dynamic collision clearance.

The navigation diagnostic snapshot includes the local vision fan, forward and
side clearances, drop and verified blockage flags, the sampled origin
provenance, and any suggested opening.
A `local_vision_route_repair` event records a repair request and
`movement_route_requested` includes the candidate waypoint. Code regressions
cover fresh/stale observations, unknown and blocked tiles, floor ambiguity,
side openings, progressing routes, and a bounded checked replan that preserves
the original destination.
