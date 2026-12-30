# Local navigation vision

The worker uses deterministic local MMAP geometry and VMAP static collision,
not screenshots or an AI image model. An ordinary owned ground survey faces
the accepted actor heading; specialized route-anchored surveys use the
matching waypoint direction. The near fan has 19 columns at 10-degree steps
from -90 to +90 degrees, and 11 rows at 0.25, 0.5, 1, 1.5, 2, 3, 4, 6, 8,
10 and 12 yards. The independent far fan has 18 columns from -85 to +85 degrees
and eight rows at 15, 18, 21, 24, 28, 32, 36 and 40 yards. There are 354 probes
including the origin; the unused far column remains Unknown. Near static
queries use a bounded probe budget (90) and a 25 ms static query budget. Far support is
advisory and does not imply static clearance or legal grade.

Each lane has at most one scan in flight and requests at most one every 200 ms.
The ten-frame history uses a one-second age, three-yard origin displacement
and 30-degree heading limit. A matching independent, fresh survey can survive
an ordinary route revision change; route-anchored observations cannot.
Authority, map, floor, assets and goal context remain subject to validation.
A replayed pose does not refresh its timestamp. A correlated settled stop
can permit a new advisory geometry scan at the unchanged accepted pose;
it does not establish a new server pose or authorize repair. The frame
retains the source provenance of its origin; local predictions are not
server movement confirmation.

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
legal grade and verified static clearance. Ordinary checked horizons require
Clear; continuously separating contact is restricted to the existing typed
short escape policy. Shortened steps sample contact at the final XY. The exact sample budget supports a maximum 7.5-yard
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
uses the baked MMAP agent, not a server-confirmed character collision shape.
The executable ordinary horizon is at most ten yards, not a required minimum.
Far cells can help rank a connected direction, never establish a movement leg. Wider coverage does not make clear samples
permission to move, and distant geometry may still be occluded or unavailable.

## Route assessment

The sensor can compare an ordinary route and an alternate candidate with the
same fresh fan. It checks bounded samples at 0.25, 0.5, 1, 1.5, 2, 3, 4, 6, 8 and 10 yards
along the path prefix, using existing nearby fan cells. This is
an advisory comparison, not exact segment validation. Samples outside the
near fan, repeated cells, uncertain geometry and incompatible floors report
unknown support. A candidate can rank ahead of another only with equally
long comparable prefixes, at least as much ground support, improved support
or static evidence, and no increase in blocked or unsafe-elevation samples. Ties retain the original candidate.
Side openings rank by near-field support first and distant preview only as a
tie-break. At most four existing side openings can be ranked. The planner
must still check route integrity, risk and the exact executable prefix.
Normal admission evaluates ordinary routes before optional alternatives.
Connected topology and verified entrance transitions can guide ranking; unknown
coverage is not proof of disconnection. No advisory opening is a MoveTo command.
Expired evidence, ties, or an invalid alternate retain the validated ordinary
route unless the movement itself is cancelled or its shared deadline expires.
The first ordinary admission can wait for an already-pending fresh scan for
at most one 200 ms interval, without changing the movement deadline. Recovery,
group following and retries do not wait for optional evidence. No new scan or
tile load is necessary for the route-prefix comparison.

## Connected route guidance

The controller may load the optional versioned `entrance-catalog.json` from
the configured AzerothCore data root when the maps, MMAP and VMAP directories
match that root. It is generated offline from physical WMO/MMAP transition
evidence. Record directions separately; only verified directional crossings
with matching current asset identities qualify for candidate guidance.
Candidate labels and unknown/disconnected topology do not authorize movement.
Ordinary viable routes retain precedence; the catalog is a fallback, not a
replacement for the semantic destination or current clearance proof. This
does not imply universal map entrance coverage or server-confirmed passage.

Generate a **new** catalog after replacing geometry or upgrading from a
catalog with size/mtime-only VMAP identities. The loader can read an older
catalog, but dismisses any site whose recorded static geometry no longer
matches. Do not update the identity fields by hand: regenerate the full
directional proof. The source generator covers Anvilmar, the Icecave and
Northshire Abbey, not every building. The presence of an Abbey site does
not prove ascent to Brother Neals.

From the workspace root, stage a catalog and test it **offline** with the
same extracted assets intended for deployment. The example below is for a
POSIX shell. Set `WOW_TEST_DATA` to the existing absolute data root first.

```sh
: "${WOW_TEST_DATA:?set the absolute extracted data root first}"
stage=$(mktemp -d) || exit 1
for dir in dbc maps mmaps vmaps; do
    ln -s "$WOW_TEST_DATA/$dir" "$stage/$dir" || exit 1
done
WOW_TEST_DATA="$stage" WOW_ENTRANCE_CATALOG_OUTPUT="$stage/entrance-catalog.json" \
    cargo test --offline --locked -p wow-engine --lib \
    lane::engine::tests::deployed_entrance_catalog_generates_directional_crossing_proofs \
    -- --exact --ignored --nocapture || exit 1
test -s "$stage/entrance-catalog.json" || exit 1
WOW_TEST_DATA="$stage" cargo test --offline --locked -p wow-engine --lib \
    lane::engine::tests::abbey_ -- --ignored --test-threads=1 --nocapture
```

The generator refuses to overwrite an existing output. Inspect the route
results separately from successful generation. The five replays cover
McBride from login, west and the wall, and both directions of the Brother
Neals journey. They do not establish live passage or quest completion.
The commands above do not replace deployed assets or restart services.

For ground corridors the bounded grade preference adds cost to angles over
12 degrees and can select a connected alternative up to 25% longer if its
weighted cost is more than 5% lower. The baked grade limits are unchanged.
Shortcut checks preserve the gentler route when a shortcut would lose that
preference. This cannot establish movement through unsafe geometry.

## Route recovery

A failed exact step or an operational stall can request a checked alternative.
A progressing route or running planning job is not interrupted just because
a scan suggests an opening. Generic stalled repair requires two distinct,
fresh, verified near-center blockages. Exact static obstruction can use a
single fresh independently verified opening. The ordinary preferred opening
remains first; after it is consumed, up to four distinct candidates in total
can be considered using verified alternatives. Specialized recovery retains
its existing bounded admission and safety rules.

There is no lane-wide three-second vision repair cooldown. For ordinary
repair with current evidence, the lane records completed attempts by mode,
actual pose, blocked direction, opening, map, semantic goal/range, current
asset and support evidence, and authority. A new timestamp or route revision
alone does not make an old attempt new. A cancelled, stale or incomplete
optional search does not create a completed failure. Structural recovery
without adequate survey evidence retains its bounded per-operation gate.
An exhausted set of openings yields to existing planning or scheduling
rather than waiting for the same scan. The bounded confirmation wait is only
for still-eligible fresh evidence. The original operation budget remains.

The worker invalidates only the matching reusable corridor. It does not
alter extracted assets or blacklist a whole tile. A fresh opening is only a
candidate waypoint; exact movement still requires support, grade, static
clearance, risk, history, ownership and current execution evidence. A
stationary zero-step static blockage can use a separately checked short
departure and independently checked useful onward segment after the existing
positive routes and admissible typed recovery fail to supply a path. This
can begin away from the goal. Both strips preserve the original semantic
destination and each is checked again for actual execution.

A narrowly scoped necessary retreat is available only after the existing
ordinary alternatives, eligible typed separation and normal nonreversing
departure search fail to provide a checked route. From an exact current
zero-positive static-blockage witness, one strictly checked step may reverse
the recent incoming direction. It must not return into an earlier visited
region, repeat a failed edge, or form a self-loop. Two independently checked
nonreturning, nonreversing successor strips must already be available from
the exact future contacts, under current MMAP/VMAP assets, floor, grade,
risk and history evidence. Each strip remains at most ten yards; the
existing parent 12-second planning deadline and actual operation budget
remain. Unproved raw tails do not authorize movement. The current owned
receipt and actual seam must revalidate the next strip before use. This is
not a general permission to reverse or a reset of movement history.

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
