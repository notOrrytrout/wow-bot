# Survival and recovery gaps

See the [full comparison with the old bot](LEGACY_REGRESSIONS.md) for the 50 reviewed behaviors, command coverage and proposed tests. Rows 1–9 cover this list.

This review compares the old bot at `d01d0de` with the current combat, movement and death paths. Old paths start in `bot/src`. Priority reflects the effect on a solo quest run. A proposed test describes the desired result.

| Priority | Feature and status | Old source | Proposed test |
|---|---|---|---|
| 1 | Player resurrection offers are missing. The old bot checked the session, control and 60-second expiry. A danger check is a new requirement. | `plugin/death.rs` lines 264–317 and 992–1042 | Hold the offer while paused or while the arrival area is unsafe or unknown. Accept once when the location is safe. Cancel corpse travel and wait for the server to confirm life. Discard the offer on expiry, session change or resurrection. |
| 1 | Self-resurrection before spirit release is missing. Soulstone maintenance alone does not perform this action. | `plugin/death.rs` lines 1043–1108 | With a server-confirmed self-resurrection spell and a safe location, try at most three times. Fall back to spirit release if the attempts fail. |
| 1 | Enemy movement is partial. The new adapter samples single linear segments on incoming packets. For complex paths it uses the reported start or stop. | `plugin/movement/server.rs` line 109 and `plugin/tests.rs` line 700 | Replay a turn with several points. Check position during a gap in packet delivery. Stop prediction on a stop, despawn or map change. |
| 1 | Route danger is partial. The current escape logic checks directions and endpoints. A path around a wall can cross a pack. | `risk.rs` lines 347–381 | Give two paths the same endpoint. Prefer the path with greater clearance along its actual segments. |
| 1 | Death memory is partial. The new bot retains recent enemy entries during recovery. The old bot also used the map, distance and number of deaths. | `risk.rs` line 96 | Increase risk after repeated deaths in the same area. Leave the same creature type unaffected on another map or more than 80 yards away. |
| 2 | A separate tactical reposition decision is missing. Existing range and sight corrections respond to a different problem. | `plugin/survival.rs` lines 80–124 | At low health near extra enemies, move away from them before the next cast. Keep direct defense ahead of pet assistance. |
| 2 | Hazard escape and cooldowns for individual failed directions are missing from the survival policy. | `plugin/combat.rs` lines 1203–1245 and 2536–2564 | Avoid a ground hazard. If one exit fails, try another and let the failed exit expire. |
| 2 | Encounter strength is partial. The new policy uses level, resources and attackers. The old policy also used rank, class and equipment. | `risk.rs` lines 50–96 | Compare normal and elite enemies at the same level. Check behavior when rank or equipment data is absent. |
| 3 | Battleground spirit-guide recovery is missing from the general death handler. | `plugin/death.rs` line 705 | Wait for a confirmed resurrection wave after queue registration. Keep open-world corpse travel separate. |

## Restored during this review

The bot can defend a companion, reassess an active escape, and try shorter exits. After unanswered corpse requests, it can try safe positions within 18, 10 and 5 yards. It must still respect the server timer and hostile clearance. Corpse reclaim and accepting a player offer are separate actions.

## CLI checks

Use `wowctl --lane 1 survival threats --json` for enemy positions and targets. Use `survival status` for the current mode and reason, `survival escape-routes` for candidate points, and `death status` for the corpse, retry count and reclaim radius. Use `death history` to check recovery transitions.

## Quest 287 blocker outside the survival comparison

The local AzerothCore base data in `data/sql/base/db_world/quest_template.sql` requires five Frostmane Headhunters and exploration of Frostmane Hold. The file `areatrigger_involvedrelation.sql` links trigger 169 to quest 287. The generated bot catalog lists only creature 1123 and the five kills. The server still reported the quest as incomplete after the fifth kill.

Add area objectives to the catalog and quest resolver. Test travel to the trigger with the correct map and geometry. Wait for server confirmation before turn-in. This is a current gap. The review did not establish support for this trigger in the old bot.
