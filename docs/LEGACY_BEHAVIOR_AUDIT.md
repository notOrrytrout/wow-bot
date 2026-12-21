# Legacy behavior audit

> This audit describes the revisions named below. For subsequent behavior, see the [change record](TRACEABILITY.md#equipment-and-quest-discovery-change-record). The original findings remain tied to their baseline.

Source comparison: current `0866682` versus original reference `d01d0de`.
This documents behavior supported by source and existing regression fixtures,
not behavioral changes or a live test.

Current shorthand: `engine.rs` and `survival.rs` are under
`crates/wow-engine/src/lane` (`survival.rs` in its `engine` subdirectory).
Legacy files below are relative to `bot/src/plugin`.

| Behavior | Status at 0866682 | Evidence and limits |
|---|---|---|
| Resurrection and recovery | Partial | Current stock self-resurrection, bounded reclaim and observed recovery are present (`engine.rs:3775`, tests `17929–17994`). Legacy also accepted a fresh, same-session incoming offer under bot control (`death.rs:288–315,581–600,1012–1032`, tests `1962–2006`); no equivalent incoming-offer path was found. Legacy freshness checks did not establish destination safety or inviter trust. |
| Reassess during and after retreat | Present, different policy | Current owned escape reassesses danger, can redirect, and can select another retreat if danger persists after arrival (`survival.rs:643–782`). Current logic can stay in retreat while an attacker remains even after choosing `continue`; legacy's attacker escape stopped when avoidance ceased (`combat.rs:1352–1382`). Current test `engine.rs:13455` covers direct defense after escape, not an end-to-end second retreat. Legacy also handled observed hostile ground hazards (`combat.rs:1387–1412`), which is not parity with current attacker-driven retreat. |
| Pet/minion assistance | Partial | Current typed pet attacks and observed pet recall exist (`engine.rs:9139`, tests `13275,15743`; `survival.rs:496–545`). Retreat recall has tighter requirements, including actual movement and a sole attacker focused on the pet. Legacy recalled and could set Defensive at retreat start (`combat.rs:1575–1596`), and could recall from ground hazards (`2242–2259`). |
| Combat interrupts work | Present for direct threats, partial overall | Current new-attacker preemption cancels lower-priority movement and can interrupt recovery (`engine.rs:2429–2438`, tests `10804,10840,13372,14952`). A pending debug action can still defer death handling if there is no qualifying threat edge (`2291–2346`). Legacy explicitly displaced ordinary cast/movement on retreat and ordinary actions during offered revival (`combat.rs:1467–1495`, `death.rs:1012–1032`). |
| Quest rewards and follow-ups | Reward selection present, follow-up partial | Current reward scoring and matching authoritative stages have regression tests (`engine.rs:12729,12820,14521`; `wow-policy/src/questing/rewards.rs`); legacy scored rewards too (`quest/services.rs:647`). Current generic work can accept an observed follow-up. Legacy explicitly refreshed the same giver after turn-in and awaited a fresh eligible offer (`packet_dispatch.rs:466–492,717,809`; `quest/work.rs:701`; `quest/services.rs:780`); that dedicated handoff was not found in current. |
| Shared quest objectives | Missing legacy ranking | Legacy selected shared creature/item sources by the number of distinct quests served, then distance (`quest/work.rs:611–673`; `modes/quest/processor_tests.inc.rs:1158–1206`). Current `next_incomplete_quest` chooses a focused or ordered quest; incidental credit is possible but no cross-quest shared-source rank was found. |
| Completed quest starvation | Partial; general regression not proven | Current verified nearby turn-ins and unverified hint handoff exist (`engine.rs:6640–6657`, tests `16242,18400,19167`). Legacy also deferred unreachable turn-ins and preserved valid work ownership (`quest/work.rs:1974`). Neither source comparison nor the short Test4 run proves permanent starvation. |
| Interrupted loot and interactions | Baseline recovery present; exact resume parity not established | Current bounded loot and interaction retries, incomplete-dialog handling, and authoritative credit tests exist (`engine.rs:13634,13731,14043,14213,14375,14521`); legacy also exercised bounded recovery (`tests.rs:1674,1803`). Direct attacker preemption can clear pending quest ownership while a separate corpse candidate can survive or be replaced by a later kill (`engine.rs:1955,2429–2438,8276`). No matched legacy/current combat-interruption fixture established a general regression. |
| Bag and vendor opportunities | Partial | Current bounded full-bag recovery uses confirmed gray sales with quest protection; it also has observed banking and vendor opportunities (`engine.rs:2540,2598–2700`). Legacy could raise a proactive need at 1–2 slots and combine bag relief, selling and repair (`player_needs.rs:166–186,340–367`, test `883`); current quest bag recovery normally starts after a loot rejection. Legacy optional auction recovery for repair funds is not a recommendation to copy (`player_needs.rs:395–415`). |
| Repair priority | Present, different timing | Current observed broken/low durability, bounded retries and active-group guard (`engine.rs:4951`, tests `12012–12106)). Legacy had more explicit urgency rules for interruptible quest travel, group preparation and a nearby repair stop (`player_needs.rs:60–108`, tests `1095–1144`). |
| Food, drink and recovery | Partial | Current guarded food/drink, regeneration targets, threat preemption and observed restocking are present (`engine.rs:3915,10675–10840`; `wow-policy/src/maintenance/mod.rs`). Legacy also selected First Aid, bounded bandage use in limited combat situations, and paused/resumed a route for recovery (`recovery.rs:83–126,248–299,541–630`, tests `654,717`). Stocking bandages is not equivalent to the missing selection/channel. |

## Offline changes after the audit

When the scheduler selects new work, it ranks observed sources by the number
of distinct ready quests they serve, then by distance. It keeps existing
travel and collection focus. Static search hints alone do not qualify.

After a matching reward confirmation, the scheduler can check the same giver
once within five seconds if no movement is necessary. A new list or offer
cancels the check. Acceptance requires an observed offer. These checks have
offline coverage. Live quest credit and follow-up behavior remain unverified.

Test danger reassessment and debug-versus-death priority before porting
more survival behavior.
