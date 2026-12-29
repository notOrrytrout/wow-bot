# Legacy restoration: third batch

- Verified remote baseline: `8afa9fc9163040169e6f8e6ed839ef1a96b5b121`.
- Verified implementation commit: `1ade328`.
- Proxy tree unchanged: `50b91bb211e59de04682513750f50b4d8314cf47`.
- All verification was offline and headless. No realm or live model provider was contacted.

| Audit | Change or confirmed block | Boundary |
|---:|---|---|
| 6 | A solo cloth caster can take one short grounded step away from a nearby observed attacker before a suitable cast; new pressure or cast activity cancels the reposition. | Narrow optional reposition, not a complete general tactical planner. |
| 15 | Retained verified rear-arc handling and added a one-attempt solo caster reposition with a two-second budget, checked routes and defense preemption. | No indefinite cadence or broad caster kiting. |
| 16 | Existing group pacing and local engagement work use available observations, but current GroupList projection provides loot method, not tank ownership, threat ranking or an active observed group lifecycle. | No authoritative threat table or tank assignment with which to restore group taunt decisions. |
| 20 | An observed fall cannot complete a ground movement or authorize a ground step. An already-owned route waits for newer matching-mover landing evidence and replans within the original time budget. Explicit controlled flight is unchanged. | No autonomous jump or synthesized landing message. |
| 41 | Individual interrupts are still grounded by an observed local cast and local spell readiness. Active casts do not establish group assignment, peer readiness, or legacy interruptibility evidence. | No authoritative roster/interrupt assignment or compatible source for group coordination. |
| 43 | Warsong escort uses an active matching queue, team, world timer, and exactly one live correctly-auraed carrier. Combat, stale evidence, changed carrier position, or route budget preempts movement. | No banner or dropped/base flag interaction, raw state interpretation, or live realm verification. |
| 47 | The real worker loop emits a typed quest query without model-provider setup. CLI capabilities distinguish deterministic runtime from offline model proposal fixtures. | A live provider is not wired and therefore live provider-failure behavior is not verified. |

## Verification

| Suite | Result | Evidence |
|---|---|---|
| Locked workspace tests | Passed: 727 passed, 0 failed, 2 ignored | `manager-workspace-4ffd75ee` |
| Local map fixtures | Passed: 2 passed, 0 failed, 0 ignored | `manager-map-fixtures-4b1247fa` |
| Formatting | Passed | `manager-format-5a71fa23` |
| Locked workspace check | Passed | `manager-check-62601079` |
| Clippy | Passed | `manager-clippy-f04a79ea` |
| Worker, supervisor, wowctl build | Passed | `manager-build-42267bad` |
| Retired specification validation (historical only) | Passed | Original receipt in Git revision `4683bb9` |

## Sanitized baseline failures

These fixtures failed before the corresponding restoration or capability disclosure.

**`manager-falling-baseline-4738b294`**

- `test action::validation::tests::ground_move_does_not_dispatch_while_falling_but_controlled_flight_remains_allowed ... FAILED`
- `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 185 filtered out; finished in 0.00s`

**`manager-landing-baseline-4ab2707e`**

- `test lane::engine::tests::observed_fall_holds_owned_arrival_until_a_newer_landing_position ... FAILED`
- `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 185 filtered out; finished in 0.00s`

**`survival-tactical-red-64c95b65`**

- `test combat::survival::tests::close_solo_caster_repositions_away_from_one_confirmed_attacker ... FAILED`
- `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 197 filtered out; finished in 0.00s`

**`quests-warsong-red-d7b40fd4`**

- `test lane::engine::tests::warsong_escort_requires_fresh_exact_carrier_and_never_repeats_the_same_approach ... FAILED`
- `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 184 filtered out; finished in 0.00s`

**`diagnostics-model-boundary-baseline-c153ffae`**

- `test capabilities_do_not_claim_a_live_model_provider_for_the_deterministic_worker ... FAILED`
- `test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 15 filtered out; finished in 0.71s`

## What remains

- Cross-attempt local obstacle memory remains unresolved (#22); exact disconnected-route caching and freshness are already covered by tests.
- Unsupported proxy paths, including Quest 287 area-trigger completion and Acherus key-on-object, were left alone.
- Reconnect/shared memory is a separate worker/store binding gap; a new proxy path would not by itself solve it.
- Group coordination remains blocked by missing validated observations, not by local interrupt or attack logic.
- Private-realm validation remains outstanding.
