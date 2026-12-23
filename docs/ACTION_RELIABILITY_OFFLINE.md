# Action reliability and performance: offline verification

Comparison checkout: `733a10d`. No proxy source, game protocol, server settings,
accounts, or movement cadence were changed in that historical offline pass.
No live validation was attempted for that pass. For later facing and movement
provenance behavior and evidence, see [Facing and movement diagnostics](FACING_AND_MOVEMENT_DIAGNOSTICS.md).

## Runtime behavior

- The NPC interaction response timer starts after submitting the original command
  to the existing transport path, not after positioning, facing or validation.
  A correlated transport rejection releases that wait. Matching giver responses
  and typed turn-in stages advance work; unrelated evidence does not.
- Quest facing progresses independently on the standard update cycle. It either
  sees authoritative facing or uses the existing bounded fallback, and then
  revalidates before retrying the original command. The fixture covers both.
- The local control channel provides independent action receipts. Their history
  is bounded per lane and not durable across supervisor restarts. Unavailable
  terminal evidence produces an explicit unknown rather than another execution.
  Rebuild the worker and supervisor together (private wire version 4).
- Bot-owned loot opens have a five-second close deadline. A lost close clears the
  local wait without recording success or discarding server-observed inventory.
  Further loot requests are blocked until the window is reconciled. The
  unchanged proxy cannot explicitly close a stale server window from this path.
- Capture stores new row sizes once, merges bounded history, skips unnecessary
  snapshots, and ends with a final read. Metadata-only output and quality
  accounting are preserved. Live receipt reads use `debug action-status` and
  `debug action-history`. See `performance summary/actions/world/movement/watch`
  for recorded measurements and `performance capture --input <bundle>` for
  a new bundle's capture counters.

## Optimized adapter replay

Run offline with:

```sh
cargo test --release --locked --offline -p wow-tentacli-adapter \
  optimized_projection_replay -- --ignored --nocapture
```

Synthetic object state, Apple M4, 8 warmup frames then 120 measured frames
per case and per instrumentation setting. The fixture covers unchanged input,
single and multiple moving units, inventory changes, entity churn, mixed
changes, and a map-change simulation. Its timings are wall-clock durations for
the adapter observation call, including projection; they are not end-to-end
realm timing or a share of live CPU. Timing counters remain opt-out via
`WOW_BOT_DISABLE_PROJECTION_METRICS`.

| Objects | Mixed p50/p95 without metrics | Mixed p50/p95 with metrics |
|---:|---:|---:|
| 100 | 10/12 µs | 9/9 µs |
| 1,000 | 107/115 µs | 108/119 µs |
| 4,000 | 673/727 µs | 699/913 µs |
| 10,000 | 2,680/3,033 µs | 2,926/3,418 µs |

The 1k/4k mixed p95 results are below the plan's 1/4 ms thresholds. Observation
counts matched with and without instrumentation. There is no evidence here for
the alternative live CPU-share threshold, and the larger fixtures did not
consistently establish the 3% instrumentation-overhead target. No selective
projection rewrite or movement pacing changes were made.

## Release CLI capture comparison

Three 30-second runs per optimized binary at 83 emitted records/s on the
synthetic Test4-rate fixture. Timings include capture output, and are not a
retest of the live 3.04 s measurement.

| Measure | 733a10d baseline | Candidate |
|---|---:|---:|
| Median CPU (user + system) | 0.372 s | 0.101 s |
| Median per-run peak RSS | 14.70 MiB | 10.28 MiB |
| Median completion delay | 54.6 ms | 31.8 ms |
| Records retained per run | 2,452 of 2,452 | 2,452 of 2,452 |

About 73% less CPU. A separate full-duration paired run matched all 2,452
canonical projected records in order and the quality report. JSON member order
differed between builds and is not part of the record schema. The harness
reports canonical and raw hashes separately. There were no sequence gaps or
unreported truncation.

One-pass smoke workloads also matched retained counts and quality: idle 92,
light 741, busy 7,379, stress 10,000 of 29,504, and five-minute sustained 10,000
of 29,954. Both intentionally capped workloads explicitly reported truncated
history. Those smoke runs checked bounded retention under load, not controlled
CPU comparisons.

Verification: 860 workspace Rust tests, three additional map fixtures, one
optimized replay fixture, 48 Python tests, and the worker/supervisor/CLI
builds passed. Clippy completed with warnings. Test4, proxy source, and remote
branches remain untouched.


## Confirmed corpse and loot-window ownership

Disappearance after combat no longer creates a corpse. Even a previously
cached corpse cannot replace a newer observation that the target is
alive. A creature must be confirmed dead when planning and validating
loot; ordinary game-object loot remains separate.

Repeated observations of the same bot-owned open window keep its
original deadline. A close for a different owner cannot clear the
active window. The timeout can report the most recent observed
corpse-looting pose flag for diagnosis only; it still cannot clear a
live client pose or record successful looting on silence.

Combined verification with the quest-route and facing changes: 796
offline tests passed across domain, state, policy, engine, and CLI.
Three existing tests remain ignored; five sandbox-blocked socket
fixtures were excluded. No live pose or latency was measured.
