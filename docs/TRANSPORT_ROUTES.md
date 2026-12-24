# Authored transport routes

The supervisor looks for `transports.json` in the bot data directory. Start
from [`transports.example.json`](../transports.example.json). A missing file
keeps transport traversal disabled. A malformed file stops the worker from
starting so a typo cannot silently change route behavior.

Each transport entry is the server gameobject entry. The passenger movement
block reports a runtime transport GUID; code must match that GUID to an
observed gameobject before it can use an authored entry. Stop numbers identify
stops for one transport. Each directed leg needs its own grounded boarding and
exit positions:

```json
{
  "schema_version": 1,
  "transports": [
    {
      "entry": 176495,
      "name": "Example transport",
      "legs": [
        {
          "from_stop": 1,
          "to_stop": 2,
          "boarding": {
            "map": 0,
            "point": { "x": 0.0, "y": 0.0, "z": 0.0 },
            "orientation": 0.0
          },
          "exit": {
            "map": 0,
            "point": { "x": 0.0, "y": 0.0, "z": 0.0 },
            "orientation": 0.0
          }
        }
      ]
    }
  ]
}
```

Replace all example coordinates before use. At worker startup, each point must
project within one yard horizontally and vertically onto a MMAP ground
polygon. Water, unknown surfaces, distant projections, missing navigation
data, and malformed catalog entries are rejected. Rejected legs remain
unavailable and are logged with the transport entry and stop pair.

For a map-aware travel goal, the engine finds a shortest chain of validated
legs from the current map to the goal map. Among equal minimum-hop paths,
it ranks validated parallel legs by the position-aware lower bound on walking
distance. This retains monotonic map progress rather than selecting a
longer-hop loop. It does not certify that the walking portion is reachable;
the usual ground route and observed passenger checks still apply. A local
same-map leg can also be
selected after ordinary ground navigation fails, when the authored stops
match the pickup and destination floors or provide a useful local ferry link.
All platform types share one lifecycle. It approaches each authored boarding
point, waits for authoritative attachment to the matching declared transport,
then waits for authoritative detachment near the authored exit. The leg's
180-second budget is wall time rather than scheduler ticks. A timed-out
passenger remains held until detached; no ordinary ground stop is issued
while attached.

A server-held cross-map transfer preserves only the semantic destination and
selected validated leg. Old movement IDs, route geometry and pending entity
interactions are discarded. A matching world arrival gets a fresh movement
ID and waits for new authoritative passenger evidence; other arrivals or
ownership changes discard the retained intent.

The transport lifecycle can represent an actively verified boarding or exit
step, but the controller **does not yet initiate platform crossings**. A
server-declared static transport base, a cached mobile transport position and
a path progress timer do not prove the current deck contact or a stable stop.
Active crossing requires verified platform geometry and ordinary passenger
movement support, plus fresh attachment/detachment confirmations. Until then,
the controller stops at the grounded authored stop rather than guessing a
platform pose or manufacturing passenger state.

The catalog does not derive stop positions from client packets or from the
moving transport's position. AzerothCore route data identifies moving
transport paths and map changes; it does not author grounded passenger
boarding and exit points.

Use the [transport catalog generation guide](TRANSPORT_CATALOG_GENERATION.md)
to derive transport entries, stop order, and map topology from AzerothCore data.
