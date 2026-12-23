# AzerothCore transport topology manifest

Run `wowctl generate transport-catalog` from the `wow-bot` directory.
The command reads the AzerothCore reference SQL files and writes
`transports.generated.json`. This output is a source topology manifest. The
runtime catalog in `transports.json` stays separately authored and keeps its
grounded `boarding` and `exit` positions.

[`transports.topology.generated.json`](../transports.topology.generated.json)
contains the 20 transport topologies generated from the local WotLK
`TaxiPathNode.dbc` data. Regenerate it with:

```sh
wowctl generate transport-catalog \
  --taxipathnode-dbc /path/to/dbc/TaxiPathNode.dbc \
  --output transports.topology.generated.json
```

The reference `transports.sql` provides transport entries and names.
`gameobject_template.sql` provides each transport's `Data0` taxi path ID.
The checked-in `taxipathnode_dbc.sql` contains its table schema but no node
rows. Without taxi path nodes, the command reports that route topology is
unavailable for each transport. The path IDs still appear in the manifest.

To generate stops and directed map legs, pass a populated taxi path SQL dump or
the local WotLK DBC file:

```sh
wowctl generate transport-catalog \
  --taxipathnode-dbc /path/to/dbc/TaxiPathNode.dbc
```

Or use `--taxipathnode-sql /path/to/taxipathnode_dbc.sql`. The generator reads
AzerothCore's `actionFlag == 2` stop frames, their map IDs, and node indices.
It uses consecutive stop frames as legs and includes the final-to-first loop
leg when the route has at least two stops. It also lists map transitions from
path teleports or map changes. It does not guess a stop from a map boundary.

The manifest marks legs with `requires_ground_points: true` and is not accepted
by the runtime. See [Authored transport routes](TRANSPORT_ROUTES.md) to add
validated boarding and exit positions. Do not use moving transport node
coordinates as passenger ground positions.

## Check authored coverage offline

Run the same ground validator used by the worker against extracted maps and
MMAPs, and compare the accepted legs to the topology manifest:

```sh
cargo run --locked -p wow-navigation --example validate_transports -- \
    wow-bot-data/transports.json /path/to/maps /path/to/mmaps \
    transports.topology.generated.json
```

The report counts validated/authored legs and validated/topology legs, lists
each missing leg by entry and stop pair, and flags map discrepancies. The
command exits unsuccessfully if authored legs fail ground validation or map
correspondence; missing topology coverage is informational. An authored
static elevator can be absent from the moving-transport topology manifest.
No files are generated or modified.

The current local catalog validates 2 of 50 topology legs (both directions
of the Undercity–Orgrimmar zeppelin). The remaining topology-only stops
require separately established grounded boarding and exit positions. Being
near a path node, even on a ground polygon, is not proof that the moving
platform can be boarded there safely.
