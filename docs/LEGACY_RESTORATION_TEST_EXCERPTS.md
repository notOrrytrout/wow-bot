# Sanitized offline regression excerpts

These failed runs are intentionally retained. The workspace baseline was blocked by local sandbox permissions; the other runs reproduce missing behavior in synthetic fixtures. No realm or private logs were used. See [verification results](LEGACY_RESTORATION_VERIFICATION.md) for the final passing runs.

## manager-baseline-workspace-9dcb2f5c

`cargo test --workspace --locked --offline`

Exit 101; 20 passed, 7 failed.

```text
test operator::tests::control_socket_resolves_aliases_and_only_toggles_operator_pause ... FAILED
test operator::tests::debug_command_requires_one_lane_and_queues_only_fresh_requests ... FAILED
test operator::tests::debug_command_is_disabled_by_default ... FAILED
test operator::tests::queued_terminal_command_without_acknowledgement_is_not_rejected ... FAILED
test operator::tests::idle_client_does_not_block_status_or_oversized_request_rejection ... FAILED
test operator::tests::existing_socket_is_never_replaced ... FAILED
test operator::tests::dropping_server_does_not_unlink_replacement_file ... FAILED
Local Unix socket bind: Operation not permitted.
test result: FAILED. 19 passed; 7 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s
```

## survival-escape-red-cd57966f

`cargo test -p wow-policy --offline --locked escape_`

Exit 101; 0 passed, 2 failed.

```text
test combat::survival::tests::escape_routes_to_the_same_endpoint_can_have_different_exposure ... FAILED
test combat::survival::tests::escape_does_not_reapproach_the_enemies_it_is_leaving ... FAILED
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 193 filtered out; finished in 0.00s
```

## survival-pull-red-6f7d31e8

`cargo test -p wow-engine --offline --locked quest_voluntary_pull`

Exit 101; 0 passed, 2 failed.

```text
test lane::engine::tests::quest_voluntary_pull_rechecks_pack_risk_on_resume ... FAILED
test lane::engine::tests::quest_voluntary_pull_matches_grind_safety_and_preserves_defense ... FAILED
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 164 filtered out; finished in 0.27s
```

## quests-resource-baseline-a59353f6

`cargo test --offline --locked -p wow-engine exhausted_resource_search_does_not_repeat_after_cooldown`

Exit 101; 0 passed, 1 failed.

```text
test lane::engine::tests::exhausted_resource_search_does_not_repeat_after_cooldown ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 162 filtered out; finished in 0.00s
```

## quests-peon-baseline-5ab8591b

`cargo test --offline --locked -p wow-policy lazy_peons_selects_only_live`

Exit 101; 0 passed, 1 failed.

```text
test questing::objectives::tests::lazy_peons_selects_only_live_observed_sleeping_target_never_attacks ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 192 filtered out; finished in 1.00s
```

## quests-taming-red-5cc8bbbb

`cargo test --offline --locked -p wow-engine hunter_taming_uses_only_the_observed_rod`

Exit 101; 0 passed, 1 failed.

```text
test lane::engine::tests::hunter_taming_uses_only_the_observed_rod_and_waits_for_authoritative_completion ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 168 filtered out; finished in 1.09s
```

## diagnostics-group-baseline-repro-ec7d3563

`cargo test --offline --locked -p wow-policy restores_follow_anchor`

Exit 101; 0 passed, 2 failed.

```text
test group::follow::tests::restores_follow_anchor_with_stable_nearest_peer_when_leader_is_ineligible ... FAILED
test group::follow::tests::restores_follow_anchor_without_offline_hostile_or_confirmed_dead_candidates ... FAILED
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 193 filtered out; finished in 0.00s
```

## diagnostics-cli-baseline-2e2d965c

`cargo test --offline --locked -p wowctl --test diagnostics restoration_snapshot_queries`

Exit 101; 0 passed, 2 failed.

```text
test restoration_snapshot_queries_distinguish_no_evidence_from_no_blockers ... FAILED
test restoration_snapshot_queries_use_worker_evidence_without_connecting ... FAILED
test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 12 filtered out; finished in 0.81s
```

## manager-memory-baseline-e428a92b

`cargo test -p wow-engine --locked --offline observation_reports_only_fresh_session_memory_counts`

Exit 101; 0 passed, 1 failed.

```text
test lane::engine::tests::observation_reports_only_fresh_session_memory_counts ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 162 filtered out; finished in 0.01s
```

## manager-trainer-detour-baseline-b09e956c

`cargo test -p wow-navigation --locked --offline validated_routes_find_bounded_cross_map_trainer_paths`

Exit 101; 0 passed, 1 failed.

```text
test transports::tests::validated_routes_find_bounded_cross_map_trainer_paths ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 37 filtered out; finished in 0.00s
```

## manager-trusted-hint-diagnostic-baseline-e53c0f32

`cargo test --locked --offline -p wow-engine search_diagnostics_identify_trusted_hint`

Exit 101; 0 passed, 1 failed.

```text
test lane::engine::tests::search_diagnostics_identify_trusted_hint_before_exploration_has_an_origin ... FAILED
test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 174 filtered out; finished in 0.00s
```
