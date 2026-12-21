# Offline reliability audit — 2026-12-21

Baseline: `c96ee64b727fb257a3b780bdad69d5b00eacc619` on Mini (arm64 macOS).
Local `main` was clean and matched its existing `origin/main` tracking ref.
The inventory contained the main checkout and 19 existing linked records
(10 named branches and nine detached records). Git already marked the 19
linked records prunable; none were changed or pruned by this audit.

## Confirmed findings and implemented changes

| ID | Finding | Change and regression evidence |
| --- | --- | --- |
| A1 · Medium | An exactly qualifying equipment improvement was rejected. | The shared comparison accepts the minimum and still rejects equal scores, below-cutoff scores, and non-finite values. `exact_one_percent_upgrade_is_inclusive` and `gear_maintenance_equips_exact_one_percent_upgrade` cover both the numeric boundary and the maintenance decision. |
| A3 · Medium | A metadata query rejected before activation was recorded as sent, blocking a later valid request. | Record deduplication only after dispatch. The observation, scripted objective, and reward paths share this rule. `blocked_item_template_query_can_send_once_after_activation` preserves Observe/Act eligibility and successful-send deduplication. |
| A4 · Medium | Mission replacement and death cleared completed hub history and its cooldown before the session ended. | Reset the pending approach but retain checked-hub state while the session remains active. `checked_hub_history_survives_replacing_quest_mission_until_world_exit` and existing death recovery coverage distinguish the two resets. |
| SC-01 · Medium | Ground waypoint projection was outside the cooperative planner budget; a late result could lose its cancellation cause. | Use the same budget for direct and joined planning, including projection/surface lookup and the return boundary. The tests cover interruption before projection, a deterministic deadline, and interruption before returning success. |
| SC-02 · Medium | The last interrupted turn-in flank could be reported as candidate exhaustion. | Keep cancellation, elapsed budget, and real exhaustion separate without changing flank geometry or risk checks. `cancellation_at_the_end_of_a_flank_batch_is_not_exhaustion` covers the last attempt. |
| SAGE-1 · Medium | An out-of-order threat sample could erase a newer sample for another enemy or overwrite a newer sample for the same enemy. | Retain newer entries, reject an older same-enemy sample, and preserve the age cap and expiry boundary. Three reducer tests cover ordering and expiry. |

## Performance and shared logic

SAGE-2 gates existing loot-roll tracking cleanup on a group-state change
instead of rebuilding the active-roll set on unrelated observations.
Duplicate starts and position updates preserve the existing clock and vote;
roster, world and loot-method resets clear retired rolls. The change does not
alter expiry semantics or reopen a vote.

An isolated optimized Rust microbenchmark on Mini measured only the prior
and revised cleanup loops. The median of seven alternating 250,000-observation
runs with 16 retained rolls and 1% group changes fell from 210.7 ns to 2.4 ns
per observation. With 4 retained rolls it was 55.6 ns vs. 0.9 ns; with 64
it was 921.4 ns vs. 9.6 ns. These synthetic measurements are not an
end-to-end engine, frame-time, or live-realm speedup.

## Verification

- Host checks and format passed. Scoped Clippy completed with the same four
  warnings as the baseline.
- Before changes: 690 ordinary tests passed across seven core crates and
  `wowctl`, with nine ignored. The four mock Unix-socket CLI cases were blocked
  by the sandbox and passed when rerun with isolated local IPC available.
- The combined changes passed 703 ordinary tests across the same packages,
  including the mock CLI cases and the new regressions; nine tests were
  ignored by the default suite. The eight map-dependent tests were run
  separately against the existing read-only fixtures and passed. Six of those
  navigation fixtures also passed in the release profile. The counter
  microbenchmark was not run.
- Release builds of the reviewed libraries and `wowctl` passed, as did the
  optimized CLI's `--help` smoke check. The selected offline Python tooling
  tests passed (39); the service test suite was not run.
- The source files on local `main` were compared byte-for-byte with the
  verified candidate. No existing worktree or branch was used for helper edits.

## Local implementation commits

| Commit | Change |
| --- | --- |
| `9057382` | Exact equipment thresholds |
| `fcffcac` | Session-scoped checked hubs |
| `31bef21` | Dispatch-aware item-template query deduplication |
| `d93bef6` | Ground route planning interruption handling |
| `2bfd2f9` | Out-of-order group threat observations |
| `59db8e1` | Group-change-gated loot-roll cleanup |

All six commits used the repository’s existing `notorrytrout` identity for
both author and committer.

The audit did not change the proxy, authentication, server protections,
account data, databases, dependencies, or build configuration. The excluded
session/protection paths and complete bot release binaries were not verified.
No bot or game service was started and no change was pushed. Windows and a
live realm were not tested. Passing local replays does not verify server
observations or actual quest credit.

## Remaining work

- Define bounded recovery for a dispatched item-template request that never
  receives an answer. Preserve existing reward fallback and don't infer
  metadata from silence.
- Add a fixture for an accepted route that produces no next step before
  authoritative arrival, and test generic movement recovery and diagnostics.
  The current operation timeout bounds this path; wider impact is unverified.
  Also distinguish deadlines from exhaustion in the lane's summary diagnostic.
- Measure the cost of cold multi-tile file reads before changing the
  cancellable loader; started reads are not preemptible.
- Decide the unarmed-warrior main-hand priority exception in a spec review.
  Verify fresh skill/equipment observations and actual quest outcomes only
  in a separately authorized realm test.

Recommended next task: add the deterministic no-next-step fixture and bounded
recovery, without treating a projected route endpoint as observed arrival.
