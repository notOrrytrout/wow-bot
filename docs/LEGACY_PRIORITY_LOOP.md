# Legacy and current priority loops

Compared the mounted legacy source at `d01d0de` with current baseline `1caf997`. This is a source comparison; the intervals below are scheduler settings, not measured live response times.

| | Legacy | Current |
|---|---|---|
| **Scheduling** | A 100 ms execution driver calls one harness in order. Semantic choices are paced separately: combat 100 ms, movement 400 ms, active 750 ms, server travel 1.5 s and idle 5 s. Some mechanical work runs outside that cadence. | The worker schedules movement at 100 ms, missions at 250 ms and snapshots at 500 ms. Missed ticks are skipped. Fresh threats and enemy casts can wake combat between ticks. Route calculation runs outside the worker actor. |
| **Priority** | Forced ownership: death, survival, combat, recovery. Voluntary choices prefer loot/skinning, readiness, needs/services, party, then mission activities, economy and maintenance. | Sequential guards: world/activation, death and recovery, safety and direct defense, dismount, group loot, battleground, pending movement, companion/bag relief, eligible maintenance, then mission. Several branches can hold a tick. |
| **Tradeoff** | Explicit activity ownership makes preemption and voluntary-work ordering easier to reason about. The serialized harness can still delay observations while awaiting a tick. | Better separation and faster potential reaction to new evidence. An earlier guard can starve later work, and a saturated outbound queue can still stretch the nominal cadence. |

**Recommendation: keep the current loop.** Port specific legacy preemption rules as regressions instead of swapping schedulers. A newly observed direct attacker must release optional food/drink recovery even before the player's in-combat flag changes. It also cancels pending local debug work before the survival tick; a command already routed cannot be recalled. The broader bag-relief wait and outbound queue scheduling were not changed here. Future changes should start by measuring or reproducing those cases, rather than changing the tick rates.

Legacy sources: `bot/src/plugin/activity.rs`, `bot/src/plugin/execution_clock.rs`, `bot/src/plugin/packet_dispatch.rs`, `bot/src/plugin/recovery.rs`, and `bot/src/plugin/harness.rs`. Current sources: `crates/wow-engine/src/lane/engine.rs` and `crates/wow-engine/src/lane/engine/debug_action.rs`.
