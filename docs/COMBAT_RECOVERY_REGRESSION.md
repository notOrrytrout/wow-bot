# Combat handoff, pet-target repositioning, and escape recovery

Base: `a43998c` (the published restoration audit).
Implementation: `2357e11`.

## Fixed and reproduced offline

- A newly observed, live same-map unit targeting the player or an existing protected companion wakes the usual survival decisions rather than waiting for the periodic mission tick. Repeated refreshes, paused lanes, and other-map observations do not wake combat.
- An already observed hostile PvE cast can trigger an eligible, ready local interrupt immediately, and periodic combat checks no longer wait on the ordinary recovery or quest-cycle throttle. The final action validator still applies. Attempts are keyed to the observed cast start; an end-time update does not resend. No chase, own-cast cancellation, party assignment, or guarantee of interruptibility is inferred.
- The bounded caster move now admits a single observed enemy targeting a confirmed living owned pet, checks routes away from the enemy rather than the pet, and rechecks the proposed landing point against known cast range. Facing alone does not establish an enemy target.
- The escape route cooldown still limits route retries. When the route has stopped and direct attackers remain, the cooldown now allows the existing validated defense instead of suppressing it.
- A calm, stationary Warlock may summon a confirmed missing or observed dead demon without delay from routine quest maintenance. This uses the existing known-spell, preference, reagent and final action-validation checks. It will not replace a live demon, assume an unobserved GUID is dead, summon near danger, or recall an already active pet.

## Offline verification

| Suite | Result | Evidence |
|---|---|---|
| Locked workspace tests | Passed: 736 passed, 0 failed, 2 ignored | `manager-workspace-87b527a3` |
| Map fixtures reported separately | Passed: 2 passed, 0 failed, 0 ignored | `manager-map-fixtures-622be14d` |
| Formatting | Passed | `manager-format-e3a51e06` |
| Locked workspace check | Passed | `manager-check-dae3fb5b` |
| Clippy | Passed | `manager-clippy-070c0f2c` |
| Worker / supervisor / wowctl build | Passed | `manager-build-99c88628` |

## Reproducing failures

- `manager-attack-handoff-red-5b634daa`: lane::engine::tests::observed_new_attacker_preempts_quest_movement_without_waiting_for_mission_tick
- `manager-cast-wake-red-c67e33cc`: lane::engine::tests::grounded_enemy_cast_observation_wakes_interrupt_without_waiting_for_the_tick
- `diagnostics-interrupts-matched-baseline-b6c4d21e`: lane::engine::tests::observed_pve_interrupt_bypasses_the_recovery_combat_cooldown_once_per_cast; lane::engine::tests::observed_pve_interrupt_preserves_own_cast_and_never_chases_an_out_of_range_cast; lane::engine::tests::observed_pve_interrupt_bypasses_pending_quest_combat_without_ending_its_task
- `survival-pet-caster-red-aed8be1b`: combat::survival::tests::caster_repositions_away_from_the_enemy_targeting_its_owned_pet
- `manager-escape-defense-red-acc315f8`: lane::engine::tests::completed_escape_does_not_idle_during_replan_cooldown_with_direct_attackers
- `quests-pet-red-33ea846b`: lane::engine::tests::calm_warlock_can_restore_missing_imp_before_recent_quest_throttle_expires

No proxy or realm configuration changed. Test4 was not started or reconnected for verification. The reports establish scheduler behavior with offline observations; they do not establish what the server accepted in the earlier live fight.
