# Tentacli local source

Upstream: https://github.com/tench-rt/tentacli
Base commit: 8dc29b48f2b784670be0569003af75eeb20c3515
Package version: 16.0.0

The root manifest, original Apache-2.0 LICENSE, NOTICE, README, src/ and tests/
are copied from the exact upstream commit. UPSTREAM-SHA256 records the original
bytes. No upstream Git metadata, cache marker, CI files or build artifacts are
included. The dependency graph remains the existing locked graph.

Local changes:
- `src/plugins/wow/wotlk/realm/object/accessors.rs`: return the first XYZ
  (world coordinates) in non-living UPDATEFLAG_POSITION data. The second XYZ
  stores the transport offset when attached. The object API test checks both
  layouts against the server field order.
- `src/plugins/wow/wotlk/realm/object/types/movement.rs`: read/write optional
  pitch and spline elevation at the configured WotLK protocol positions.
- `src/plugins/wow/wotlk/realm/object/update_object.rs`: require exact consumption
  of the decoded UPDATE_OBJECT body before any object/lifecycle mutation.
  Validate the single zlib stream and declared decoded size (local supported
  limit 16 MiB minus four bytes, based on configured server queue accounting),
  including its checksum and full input consumption.
- `src/plugins/wow/wotlk/realm/object/player_move.rs`: mechanically update the
  existing test fixture for the two new optional fields.

- Client socket lifecycle and WotLK reconnect configuration: remove elapsed-time
  connection, initialization, read, write, and retry expiry policies. Use explicit
  transport outcomes, cancellation, and bounded failure attempts. WebSocket
  delivery remains interruptible by shutdown instead of a timer.

These changes do not replace the shared parser, mutate the Cargo checkout or
change stock compression framing. The wow-bot raw adapter regressions exercise
the local dependency.
