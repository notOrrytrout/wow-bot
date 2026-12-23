# Old bot behavior compared with main

The reference is `Wow_dev_work/refs/ref-wow-bot-old` at `d01d0de`. The current checkout is `wow-bot` at `7a24f09`. This is a source review. It covers the paths below. It does not establish that every old path worked on a realm or that every difference was accidental.

The 50 entries include 14 missing paths, 23 partial features, 6 dispatch gaps and 7 cases that need verification.

**Start with rows 1–5, 10 and 11 for solo survival.** For Frostmane Hold, see the separate [quest 287 finding](SURVIVAL_GAPS.md#quest-287-blocker-outside-the-survival-comparison). Both versions need evidence for that trigger. Fixing combat alone cannot finish that quest.

- **Missing** means the old code has an execution path and I found no equivalent in the current action or runtime path.
- **Partial** means some related behavior remains. The row identifies what appears to be lost.
- **Dispatch** means the normal proxy command encoder has no matching arm. A policy or validation test can pass without sending that command.
- **Verify** means a different design may cover the behavior. Run the proposed check before porting anything.

Old source paths start at `bot/src` unless specified. Current paths use [engine](../crates/wow-engine/src/lane/engine.rs), [policy](../crates/wow-policy/src/), [actions](../crates/wow-domain/src/actions.rs), [encoder](../crates/wow-proxy/src/runtime/gameplay.rs) and [catalog](../crates/wow-infra/data/world-knowledge/azerothcore-catalog.json). The last column gives a proposed regression test, not a recorded result.

## Survival and recovery

Rows 1–9 correspond to the [existing survival list](SURVIVAL_GAPS.md). Its source references and test procedures still apply.

| ID | Status | Old capability and source | Current gap and check |
|---|---|---|---|
| 1 | Missing | Accept another player's resurrection offer, `plugin/death.rs:992` | The engine can reclaim its own corpse. It has no offer response. Test expiry, session change, manual control and a single acceptance. Checking danger at the arrival location is a new safeguard. |
| 2 | Missing | Self-resurrection before release, `plugin/death.rs:1043` | Maintaining a Soulstone does not use a self-resurrection spell. Test a usable spell, failure and bounded fallback to release. |
| 3 | Partial | Timed movement along multiple segments, `plugin/movement/server.rs:395` | [Motion adapter](../crates/wow-tentacli-adapter/src/runtime/motion.rs) samples a single linear segment on incoming traffic. Test turns, stops and silent intervals. |
| 4 | Partial | Risk along actual route segments, `risk.rs:347` | Escape scoring samples straight directions. Compare two routes around a wall with the same endpoint and different exposure. |
| 5 | Partial | Persistent death locations, `memory.rs:1116` and `risk.rs:96` | Recent creature entries expire with the recovery hold. Repeat deaths near one spawn, reconnect, and check that distant spawns stay unaffected. |
| 6 | Missing | Tactical reposition before full retreat, `plugin/survival.rs:80` | Range and sight correction remain. Test low health with additional nearby enemies and a safe casting position. |
| 7 | Partial | Ground hazard escape and per-exit failure cooldowns, `plugin/combat.rs:1245` | General escape retries remain. Test a hostile ground effect and one failed direction. |
| 8 | Partial | Class, equipment and enemy rank in fight estimates, `risk.rs:50` | The current estimate uses level, resources and attackers. Compare an elite and a normal enemy with equal levels. |
| 9 | Missing | Battleground spirit guide and wave, `plugin/death.rs:705` | Test queue confirmation and prevent a normal corpse run while queued. |

## Combat, pets and movement

| ID | Status | Old capability and source | Current gap and check |
|---|---|---|---|
| 10 | Partial | Recall a pet during retreat or danger, `plugin/combat.rs:2159` and `plugin/combat/orchestrator.rs:849` | Pet attack, defense and autocast remain. No follow command appears in actions. Test that a fleeing owner can disengage without the pet holding the pack. |
| 11 | Partial | Check voluntary pulls across modes, `combat/mechanics/targeting.rs:429` | The cluster check in [the grind policy](../crates/wow-policy/src/missions/grind.rs) is private to grinding. Compare quest and grind choices at low health near a pack. Preserve direct defense. |
| 12 | Missing | Reject unsafe pet paths, `plugin/combat.rs:1154` | The engine sends pet attack after dispatching the player's attack. Test a pet path through a hazard while the player has clear sight. |
| 13 | Missing | Directed pet interrupt, `plugin/combat.rs:2393` | Player interrupts and pet autocast remain. Test a pet interrupt when the owner's interrupt is unavailable. |
| 14 | Partial | Cancel automatic shots, attacks and pending casts, `plugin/execution_clock.rs:381,1600` | Stopping movement or clearing local work does not confirm a server cast stopped. Test retreat during a cast and target loss during auto shot. |
| 15 | Verify | Solo caster spacing and rear positioning, `plugin/action_executor/combat.rs` and `plugin/combat/tactical_movement.rs:74` | Compare a pursuing melee enemy and a rear-only attack. Existing sight and range recovery may cover some cases. |
| 16 | Partial | Tank recovery of enemies attacking allies and threat limits, `combat/mechanics/targeting.rs:129,235` | Group encounter selection remains. Test taunting a loose attacker and reducing damage when threat approaches the tank's. |
| 17 | Partial | Sit to recover and stand on interruption, `plugin/recovery.rs:294,504` | Food, drink and recovery timers remain. Test the actual posture before eating and when attacked. |
| 18 | Missing | Autonomous water entry, swimming and exit, `plugin/movement/local.rs:2364,2529` | The navigation controller has ground and flight modes. Test a shoreline crossing in both directions. |
| 19 | Partial | Backward and lateral movement, `plugin/movement/local.rs:2376` | The proxy recognizes player strafe input. Bot MoveTo faces the destination and moves forward. Test retreat while facing the attacker. |
| 20 | Verify | Falling and landing transitions, `plugin/movement/local.rs:2454` | Check a walk off a short ledge against server landing and floor observations. Terrain projection alone does not prove landing support. |
| 21 | Partial | Elevator boarding, stability and recovery, `plugin/movement/local.rs:50–275` | General transport legs remain. Test waiting for an elevator, boarding, changing floors and resuming the original route. |
| 22 | Verify | Local obstacle history and stuck detection, `vision.rs:115,218` and `plugin/movement/vision.rs:34` | Original audit: navigation geometry and progress diagnostics remained. Follow-up: [bounded local navigation vision](LOCAL_NAVIGATION_VISION.md) now feeds checked route recovery; geometry, ownership and movement regression tests cover this behavior. |

## Quests, professions and services

| ID | Status | Old capability and source | Current gap and check |
|---|---|---|---|
| 23 | Missing | Recover a failed quest, `plugin/modes/quest/services.rs:9` | No quest removal command. Test explicit permission, confirmed log slot, combat exclusion and reacquisition. Never remove an active quest merely because travel failed. |
| 24 | Missing | Hunter taming rods, `world_knowledge.rs` and `plugin/modes/quest/work.rs:1339` | Catalog quests 6064, 6084 and 6085 contain rods but no creature targets or item-use rules. Test each rod against its intended creature. |
| 25 | Partial | Unlock the Acherus prison, `plugin/modes/quest/work.rs:975` | Quest 12848 has a creature objective but no tool, spell or item-use rule. Test the key and prison interaction before combat. |
| 26 | Partial | Select only sleeping Lazy Peons, `plugin/modes/quest/work.rs:1203` | Quest 5441 has a blackjack rule. The current resolver selects a live target without the old sleep aura 17743 check. Place an awake peon closer than a sleeping one. |
| 27 | Verify | Recover idle quest work, `plugin/modes/quest/work.rs:1847` | Current code retries routes. Test a stale active task, a missing target and another actionable quest. Never infer objective credit. |
| 28 | Missing | Spend talent points, `plugin/modes/quest/services.rs:137` | Talent observation remains. Test an allowed build, prerequisites and confirmed point consumption. |
| 29 | Verify | Collection limits and completion, `collection.rs` and `plugin/modes/quest/services.rs:482` | Test an allowlisted quest collection, confirmed completion, pending loot and stopping before the next acquisition. |
| 30 | Dispatch | Gather a resource, `plugin/modes/gather.rs:211` and `plugin/action_executor/service.rs:58` | Engine selects Gather. Test the complete path from a reachable node to inventory confirmation. |
| 31 | Dispatch | Equip a fishing pole, cast, identify and use the owner's bobber, `plugin/fishing.rs:97,171` | Engine selects Fish and Gather. Test both commands and ignore other players' bobbers. |
| 32 | Partial | Automatic crafting with recipe and focus checks, `plugin/player_services.rs:755,885` | The crafting policy checks requirements. No runtime caller of can_craft was found. Test missing focus, missing reagents and inventory confirmation. |
| 33 | Missing | Bind at an inn and use the hearthstone, `plugin/player_services.rs:588,625` | Both legacy options are ignored. Test a valid bind destination, cooldown and interrupted travel. |
| 34 | Missing | Flight master routes, `plugin/player_services.rs:677` | No taxi query or activation command. Test fare, known nodes and confirmed arrival. A transport flag is insufficient. |
| 35 | Partial | Full bag fallback, `plugin/action_executor/service.rs:601` | Vendor relief remains. Old item deletion has no equivalent command. Keep this disabled unless a separate item policy explicitly authorizes it. |
| 36 | Dispatch | Trade negotiation, `plugin/action_executor/social.rs:5` | TradeAccept has validation but no encoder arm. Opening, editing and canceling offers are also absent. Test invalidation when an offer changes. |
| 37 | Dispatch | Auction search, purchase, posting and cancellation, `plugin/action_executor/service.rs:58` | AuctionBuy lacks an encoder arm. Other listed operations lack typed commands. Use offline fixtures for all asset changes. |

## Group, battleground and agent features

| ID | Status | Old capability and source | Current gap and check |
|---|---|---|---|
| 38 | Missing | Accept or decline a group invitation and leave a broken group, `plugin/action_executor/social.rs:210` and `plugin/player_services.rs:1121` | Group observations remain. Test a current invitation, an expired invitation and confirmed roster changes. |
| 39 | Missing | Resurrect a fallen teammate, `plugin/modes/group.rs:78` | Test a partial wipe with a living healer, enough mana and a safe target. This differs from accepting a resurrection. |
| 40 | Partial | Wait for stragglers and choose safe stack or spread positions, `plugin/modes/group.rs:247,363,400` | Follow and role distances remain. Test a lagging member and a blocked or dangerous formation point. |
| 41 | Partial | Assign group interrupts, `plugin/modes/group.rs:581` | Local interrupts remain. With two eligible bots, test one designated interrupt and a fallback. |
| 42 | Verify | Track a raid boss reset, `raid.rs` | Test loss of combat at partial health versus a full reset. Check that group encounter work clears only on sufficient evidence. |
| 43 | Partial | Battleground objective routing, carrier escort and banner selection, `plugin/modes/pvp.rs:553,855,1324,1453` | Queue, status and combat remain. Test a friendly flag carrier, contested base and friendly banner. |
| 44 | Dispatch | Enter and exit vehicles, `plugin/action_executor/combat.rs:1010` | VehicleCast exists. EnterVehicle lacks an encoder arm and no typed exit exists. Test the full control handoff. |
| 45 | Dispatch | Scheduled social replies and chat, `plugin/social.rs:160` and `plugin/action_executor/world.rs:5` | Policy can propose Chat. Test the encoder with a synthetic whisper and reject stale recipients. |
| 46 | Partial | Goal work with inventory targets and child tasks, `plugin/modes/goal.rs:21,156,292` | Engine tick_goal delegates to active quest work. Test a material goal with no active quest and stop at the exact count. |
| 47 | Partial | Model inference and context-sensitive tools, `llm/inference.rs:213` and `llm/tools/registry.rs:255` | Provider and validation interfaces remain. Verify a mock provider, current tool permissions, stale replies and deterministic fallback through a running worker. |
| 48 | Partial | Learned facts, outcome suppression and shared group experience, `memory.rs:569,669` | Storage helpers remain. Test whether a successful route or repeated failure informs a later session and expires correctly. |
| 49 | Verify | Bulk goals, replanning and memory inspection, `supervisor/api.rs:108,337,409` | Compare the old operator actions with current supervisor and CLI controls. Test each operation with a local fixture. A different interface is acceptable. |
| 50 | Partial | Runtime tuning compatibility, old `bot-config/src/runtime_tuning.rs` | [Config reader](../crates/wow-infra/src/config/source.rs) explicitly drops legacy sections and individual keys. Verify warnings and replacement settings before migrating a configuration. |

## Dispatch check

I compared the variants of GameplayCommand with the match arms in encode_gameplay_command. Both proxy paths call that function. See [runtime.rs](../crates/wow-proxy/src/runtime.rs) at lines 1944 and 2659. The fallback returns an error. A validated action or a queued worker event cannot prove an upstream write.

| Command with no direct encoder | Current evidence | Next check |
|---|---|---|
| Gather | Engine lines 2133 and 2213 select it for nodes and bobbers. | Trace a node and a bobber separately. |
| Fish | Engine line 2243 selects it for a cast. | Trace a cast and confirm the resulting bobber. |
| TradeAccept | Validation checks the offer generation. | Confirm a complete authorized transaction in a fixture. |
| AuctionBuy | Validation checks the purchase. | Confirm listing identity and price in a fixture. |
| EnterVehicle | Validation and range checks exist. | Confirm server control of the vehicle. |
| Chat | The social policy constructs the command. | Confirm delivery to a synthetic recipient. |
| UseItem | Validation accepts an item and target. Current gameplay uses UseItemInstance with a slot and item ID. | Check callers before changing anything. The missing generic arm alone does not establish lost item use. |

## What to retain

- Keep the current shared combat selector. It selects interrupts, emergency heals, dispels and class priorities. Compare the specific missing decisions before copying class modules.
- Keep the existing pet summon, revive, attack, reaction, autocast and owner defense paths. Test pet recall independently.
- Keep equipment upgrades, repair, training, poison application, mail collection and bank deposits. An ignored tuning key does not establish that its underlying feature is absent.
- Keep the catalog rules for Inoculation (9303), Gift of the Naaru (9283), Lazy Peons (5441) and the Eye of Acherus tool (12641). Rule presence alone does not establish successful completion.
- Keep the current route pacing, floor checks, bounded loot retries, blocked-target deferral, escape reassessment and closer corpse retries. Port one missing decision at a time and test it through the existing engine.
- Treat the legacy setup app, operator API and model integration as separate products for comparison. This review did not test every setup screen, service endpoint, class rotation or server encounter.

## Expanded restoration tracking

See [source inventory](LEGACY_SOURCE_INVENTORY.md) for the Git and archive inventory and [restoration matrix](RESTORATION_MATRIX.json) for the complete row-level disposition and verification. The original 50 audit classifications above describe the starting point rather than a new claim of coverage.

| ID | Additional behavior | Baseline finding |
|---:|---|---|
| 51 | Bounded search after trusted hints | Same bounded policy across monster, item and eligible gathering search; stable evidenced area, not player drift. |
| 52 | Quest 287 explicit exploration | Area trigger 169 on map 0 requires server confirmation; no typed area trigger path verified. |
| 53 | Observed trainer and cross-map service routing | Protected worktree has trainer test and validated route fixture; no action should be credited by arrival prediction. |
| 54 | Quest and memory structured CLI diagnostics | Existing per-run diagnostic snapshots; add only evidence-backed views without external calls. |

Historical tests are retained where still valid, adapted when an interface changed, deduplicated against existing coverage, marked superseded when current behavior is stronger, and blocked when an unchanged interface cannot execute them. Examples include retained death/pet and search-exhaustion fixtures, adaptable caster/group and trainer tests, and unavailable stand-state/area-trigger dispatch.

## Historical regression test disposition

| Historical intent | Treatment |
|---|---|
| Corpse recovery and pet checks | Existing branch counterparts retain the discovered regression tests. |
| Exhausted known quest hints and cave travel | Existing tests retained; shared resource/item/creature search and safe local ring tests add coverage beyond them. |
| Gather movement without locally grounded objective evidence | Retain the current stronger non-roaming regression from `1a10a02`. |
| Actual route danger, per-exit backoff, voluntary pulls, sleeping quest target, and exact hunter rod | Adapted to the current policy/worker action types and verified offline. |
| Confirmed rear-arc positioning | Adapted fixture passes the current path; no proactive caster cadence inferred. |
| Trainer transport | Adapted protected-checkout two-leg fixture with a bounded walking estimate. |
| Raid reset, battleground objectives, and legacy material goals | Don't port stale interfaces. The old battleground lifecycle test was superseded by queue/status coverage in `3991ebf`. |
| Recovery posture, swimming, taxi, quest abandon, trade, auction, and vehicle exit | Runtime regressions cannot demonstrate these behaviors without their unavailable observation or dispatch paths. |
| Diagnostic cadence | Legacy scheduler internals are obsolete; current bounded logging retained and CLI synthetic fixtures cover selected run, stale state, missing fields, and limited memory. |

See [verification results](LEGACY_RESTORATION_VERIFICATION.md) for combined runs and boundaries.

## Remote-baseline continuation

See the [continuation report](LEGACY_RESTORATION_CONTINUATION.md) for timed motion, passenger recovery, local death-risk evidence, and collection cutoff results from the fetched `723f4c0` baseline. The [matrix](RESTORATION_MATRIX.json) records which behaviors remain incomplete.

## Third batch

See [grounded movement, tactical, escort and worker verification](LEGACY_RESTORATION_THIRD_BATCH.md) from remote baseline `8afa9fc`. The [matrix](RESTORATION_MATRIX.json) lists the remaining capability gaps.

## Follow-up source and plan cross-check

A [follow-up plan audit](LEGACY_RESTORATION_PLAN_AUDIT.md) at published `45c2f51` reconciles this inventory with both plans and identifies additional implementable gaps.

## Combat follow-up

See [combat recovery regression evidence](COMBAT_RECOVERY_REGRESSION.md) for prompt threat handoff, PvE interrupt scheduling, pet-targeted caster moves, and safe Warlock companion recovery. Coordinated group interrupts and active-pet recall remain outside this fix.
