# Quest decisions and facing: offline review

This is a historical review of the named saved runs and source revisions. The one-second
fallback in the saved evidence is not current policy. For current behavior,
see [Facing and movement diagnostics](FACING_AND_MOVEMENT_DIAGNOSTICS.md#current-facing-and-movement-provenance).

## Saved runs

- **Quest 3096, 27b9751:** The scheduler selected the static turn-in hint at
  00:27:15 UTC. Movement 13 installed a 169.21-yard route and arrived 4.48
  yards from the hint at 00:27:38.960. It then resumed a quest-giver status
  query and moved on to quest 3901. The full lane navigation log confirms
  arrival despite the bundled capture's truncation. No matching turn-in
  command or reward appears in the available trace. This is a hint-to-NPC
  handoff, not evidence that route planning or reward validation failed.
- **Quests 380 and 3096, 220bb3f:** At the start of the 3901 trip the
  stock static turn-in hints were 327.7 and 335.8 horizontal yards away.
  The 3901 objective hint was 217.5 horizontal yards away; its installed
  route was 253.6 yards. Horizontal hint distances are not routed lengths
  or evidence of a live NPC. Continuing 3901 was a reasonable choice on
  that incomplete evidence. Quest 380 earned objective credit, not a
  recorded reward.
- **Facing, 220bb3f:** Three one-second fallback events followed facing
  preparation for spell 1752. The middle episode had at least nine
  equivalent requests for the same target and orientation roughly 250 ms
  apart. Kill credit arrived just after the final repeated request;
  subsequently the pending face delayed corpse loot until fallback. The
  log does not prove what orientation feedback the server sent.

## Design and limits

The legacy worker ranked eligible turn-ins by distance while protecting sticky
active work. It did not compare against objective travel. This pass keeps the
existing quest validation, handoffs, and ordinary movement planner. Safe
in-range turn-ins take priority. Nearby walks are considered only on the same
map and floor with a verified giver and a clear distance advantage. Arrival at an authored hint does not prove NPC identity or reward eligibility.
If the giver is missing, defer that hint and check current giver evidence.
A rejected or unanswered quest interaction does not hold the scheduler.
Keep the exact receipt separate from eligibility for another attempt.
Same-NPC follow-up work is selected from fresh authoritative observations;
there is deliberately no separate multi-town route planner or reward policy.

The CLI exposes recent recorded selection and bounded alternatives through
`quest priorities`, `quest explain <quest-id>`, `quest turn-ins`, and
`quest plan`. An unresolved location stays unverified rather than becoming
a claimed route. Facing start and terminal records are correlated by action
ID. Do not send an equivalent turn just because time passed. A matching write
can support revalidation; only a qualifying server sample confirms heading.
Target removal or death cancels the stale combat prerequisite. Live reward confirmation
and new instrumentation are pending a separate live test.
