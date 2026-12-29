# Legacy restoration continuation

- Latest fetched baseline: `723f4c0acc312e93dc1ece0411ea9375d6a0f619`.
- Verified continuation implementation: `143232a`.
- Proxy tree unchanged: `50b91bb211e59de04682513750f50b4d8314cf47`.
- Verification ran offline without Terminal windows. No realm was started or contacted.

| Audit | Integrated evidence | Remaining boundary |
|---:|---|---|
| 3 | Supported ground splines follow bounded, already-decoded linear waypoints using server duration. Stops and fresh object movement evidence take precedence. | No nonlinear projection or independent tick-time publication during a wholly silent world stream. |
| 5 | A confirmed death remembers nearby directly targeting units with character, map, area, floor, expiry, and capacity bounds. Recent encounters inform reclaim and escape only where the evidence matches. | Session-only; reconnect persistence is not wired. |
| 21 | An already-attached passenger can resume a validated same-map elevator traversal. Unknown attachment pauses, wrong attachment blocks, and only a unique nearby authored exit on the requested floor can resume ground travel. | No automatic platform boarding, inferred detachment, or live elevator verification. |
| 22 | Verified current exact failure caching, stale geometry rejection and bounded stall handling. Added an isolated negative-route cache regression. | Legacy obstacle memory across nearby attempts remains unimplemented; cover the actual cache rather than treating it as vision. |
| 25 | The verified backpack key must be used on the observed prison game object before report-use; unit-target item use and direct game-object spell cast are not equivalent. | The unchanged action/dispatch interface does not support the equivalent key-on-object transaction. |
| 27 | A satisfied or unsupported focused quest yields to other active work under the existing bounded retry policy. | Does not infer progress, abandon quests, or fabricate supported objectives. |
| 29 | Queued and resumed collection actions stop when observable inventory meets the actual required count or the active quest is removed. The count does not authorize turn-in. | Unrelated generic post-combat loot behavior is unchanged. |
| 48 | In-memory primitives and database clear exist, but no authorized persistent read/write worker binding or stable per-character lifecycle was found. | Requires a stable worker/store binding, scoped persistent read/write authority, and lifecycle/forget handling. |

## Offline checks

| Check | Result | Evidence |
|---|---|---|
| Locked workspace tests | Passed: 717 passed, 0 failed, 2 ignored | `manager-workspace-6d5fb9ae` |
| Previously ignored local map fixtures | Passed: 2 passed, 0 failed, 0 ignored | `manager-map-fixtures-e0d19bbb` |
| Formatting | Passed | `manager-format-532989c4` |
| Locked workspace check | Passed | `manager-check-71118932` |
| Clippy | Passed | `manager-clippy-704fc9fd` |
| Worker/supervisor/wowctl builds | Passed | `manager-build-e56a28ac` |
| Retired specification validation (historical only) | Passed | Original receipt in Git revision `4683bb9` |

## Sanitized failing-baseline excerpts

These are expected failures from new regression fixtures before applying their corrections. No credential or realm data is present.

**`survival-motion-red-898502e1`**

- `test runtime::motion::tests::parsed_linear_turn_advances_by_server_duration_and_stop_supersedes_it ... FAILED`
- `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 23 filtered out; finished in 0.00s`

**`diagnostics-death-risk-baseline-a12e84c6`**

- `test lane::engine::tests::death_risk_reclaim_does_not_leak_to_remote_spawns_of_the_same_entry ... FAILED`
- `test lane::engine::tests::death_risk_reclaim_uses_current_direct_attacker_even_without_a_prior_assessment ... FAILED`
- `test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 175 filtered out; finished in 0.00s`

**`manager-elevator-baseline-f83d1928`**

- `test movement::transport::tests::will_not_complete_or_walk_an_elevator_exit_from_another_transport ... FAILED`
- `test movement::transport::tests::recovers_an_already_attached_elevator_passenger_and_waits_for_exit_floor ... FAILED`
- `test result: FAILED. 3 passed; 2 failed; 0 ignored; 0 measured; 172 filtered out; finished in 0.00s`

**`quests-collection-red-5f3d6d8e`**

- `test lane::engine::tests::collection_count_reaching_target_cancels_queued_acquisition_before_dispatch ... FAILED`
- `test result: FAILED. 3 passed; 1 failed; 0 ignored; 0 measured; 173 filtered out; finished in 1.01s`

**`quests-yields-red-a53a0270`**

- `test lane::engine::tests::satisfied_or_unsupported_focused_quest_yields_to_other_available_work ... FAILED`
- `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 176 filtered out; finished in 1.29s`

**`manager-removed-quest-baseline-710ebaff`**

- `test lane::engine::tests::removed_quest_does_not_resume_stale_item_acquisition ... FAILED`
- `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 183 filtered out; finished in 0.00s`

The [matrix](RESTORATION_MATRIX.json) records remaining unresolved or capability-blocked work.
