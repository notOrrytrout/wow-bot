# Quest capability matrix

Snapshot: `28b3b86256bc4e8cd8bdb49d64e557a2e2de5b03`. This is a read-only
source review of the current worker and the original `ref-wow-bot-old`,
not evidence of live completion. “Supported” means the ordinary case
represented in the current quest model, not every quest that shares a name
or objective text. “Missing authority” means the worker cannot establish
when the action is allowed or when the goal is complete. Do not infer a
missing proxy operation from a missing policy, catalog row, or observation.

| Objective class | Status | Verified behavior and boundary |
|---|---|---|
| Kill creatures | Supported | Hydrated creature entry/count, observed target, established combat and authoritative journal progress. A static spawn or POI is a search hint, not a target or proof of credit. Policy `objectives::resolve`; tests `live_target_wins_over_poi_hint` and `later_live_objective_wins_over_first_objective_search_hint`. |
| Collect dropped items | Supported | Authored loot-source entries, observed live source or corpse, authoritative inventory count and target exclusions. Tests `item_sources_honor_corpse_and_target_exclusions`, `item_objective_uses_authoritative_inventory_count`, `quest_loot_completes_only_after_authoritative_item_count_increases`. Uncataloged item source remains unknown. |
| Collect game objects | Supported for cataloged loot sources | `GroundedItemGameObject` uses a matching observed object; shared interaction/loot confirmation does not treat opening the object as earning the required item. Static locations and a matching object entry are separate evidence. Exotic objects requiring undocumented scripts are not covered. |
| Explore an area | Partial: exact verified case; missing generic catalog/authority | Quest 287, Frostmane Hold: exact stock ground volume and headhunter prerequisite, then typed action and authoritative journal confirmation. `questing/frostmane.rs`, engine `frostmane_exploration_uses_grounded_position_only_after_kills_and_waits_for_journal`. A generic XY quest marker is navigation only, never exploration credit or permission to trigger an area. |
| Speak to NPC | Partial | Observed giver acquisition, dialog, follow-up and turn-in are supported. A generic intermediate “speak-to” step cannot be inferred from a positive creature objective: stock `RequiredNpcOrGo` can identify different credit semantics. Missing general talk-objective metadata and matching progression semantics; no new generic operation needed for ordinary interaction. |
| Use an item | Partial: reviewed recipes for quest behavior only | Exact scripted objective entry, owned item instance, authoritative item-template spell, current target eligibility and journal credit. `GroundedScriptedItemUse`; tests `inoculation_uses_grounded_item_rule_for_authoritative_live_target`, `item_use_metadata_status` coverage, and `lazy_peons_selects_only_live_observed_sleeping_target_never_attacks`. Arbitrary quest items, targetless scripts and guessed casts are not supported by those examples. |
| Cast a spell | Partial: reviewed quest spells | Known spell, verified objective-specific target and normal readiness, or a spell explicitly offered by an observed controlled mover. Tests `survivor_requires_observed_gift_of_the_naaru_instead_of_attack`, `controlled_eye_uses_observed_siphon_instead_of_attack`. Missing generic spell-to-quest mapping. |
| Activate a game object | Supported for ordinary grounded GO credit; partial for control/scripts | `GroundedGameObject` and `GroundedQuestTool` go through distinct observed action and progress paths; repeat attempts use bounded recovery, not speculative completion. A scripted tool or shared loot-source object is not interchangeable with ordinary GO credit. |
| Deliver an item | Partial | Turn-in with an authoritative receiver and `RequestItems { can_complete: true }` followed by reward is supported, including refusal for missing requirements. Transfer to an intermediate recipient is not inferred without an exact credited interaction or item-use rule. Test `turn_in_evidence_requires_matching_giver_and_next_stage`. |
| Escort NPC | Missing quest authority/catalog | No generic quest escort lifecycle (accepted escort, exact actor, phases, failure/arrival) in typed quest state. Warsong flag-carrier escort is a battleground policy, not proof of quest escort support. Original generic quest implementation not established. |
| Defend NPC | Missing quest authority/catalog | Ordinary combat can react to actual threats; no generally verified binding from quest objective to protected NPC, defense waves or terminal state. Original generic implementation not established. |
| Quest chains | Partial | Confirmed reward and bounded same-giver offer refresh/follow-up are present; they respect server authority and do not imply chain order. General chain, prerequisites/exclusions, cross-NPC next-step planning and exclusive-group resolution are missing in the catalog exposed to the planner. See semantics below. |
| Scripted events | Partial: explicit verified cases | Taming rods, sleeping peons, selected controlled-mover quests and Frostmane show different scoped workflows. Stock event scripts are not imported into a general quest executor; no inferred quest credit, arbitrary trigger dispatch or automatic interpretation of gossip prose. |
| Class quests | Partial | Static starter hints have class masks; quest-specific actions require actual class/spell/item state (e.g. exact Hunter taming rod and target). `hunter_taming_uses_only_the_observed_rod_and_waits_for_authoritative_completion`, `taming_prerequisite_yields_to_other_active_work`. This does not cover all class scripts, prerequisite chains or mutually exclusive choices. |
| Timed quests | Missing catalog and time/failure authority | Neither the hydrated quest definition nor progress stores a quest deadline, start timer or failed state. Generic action timeouts are not quest timers. Stock `TimeAllowed` alone is not a current character deadline. Original generic timed-quest execution not established. |

## Catalog, chain, and prerequisite semantics

- `wow_state::quests::{QuestDefinition, QuestProgress}` exposes identity/title,
  optional POI map+XY, target and item rows, objective counts and completion.
  Observed offers, active journal, and turn-in stages remain authoritative.
  There is no general prerequisite/chain field in that interface.
- `tools/build_world_knowledge.py:213–248` reads local stock AzerothCore
  `quest_template_addon.sql`, but projects **only** `ID` and
  `AllowableClasses` from that table; `QuestStart.allowable_classes` guides
  static starter discovery. Creature/game-object starter and ender relations,
  spawn locations and loot sources are navigation/source evidence, not offer
  eligibility. A zero class mask is unrestricted, not proof a quest is offered.
- Stock `quest_template_addon.sql:26–38` also defines `PrevQuestID`,
  `NextQuestID`, `ExclusiveGroup`, skill and reputation fields; stock
  `quest_template.sql:35,96` defines `RewardNextQuest` and `TimeAllowed`.
  None is exposed in the current general quest model. Do not derive chain
  edges from adjacent IDs, shared giver, sort/category, name or loot relation.
  Before projecting these columns, verify signed/group semantics against the
  local stock server requirements and keep quest offer/credit server-grounded.
- Area relationships, conditions and scripted events are separate stock data
  (`areatrigger_involvedrelation.sql`, `conditions.sql`, `smart_scripts.sql`);
  existence of a stock row does not prove sufficient runtime evidence to
  automate that event. No generic proxy limitation is assigned without a
  matching, otherwise authorized typed action and verified missing dispatch.

## Historical comparison and routing

The original `bot/src/plugin/modes/quest/work.rs:611–673` preferred an
objective entry shared by more active quests, then distance and stable ID;
current `questing::objectives::shared_source` and the engine regression
`shared_source_counts_distinct_ready_quests_before_distance` establish that
the main behavior is present at this snapshot. It does not group speculative
targets or grant multiple credits. The original same-giver follow-up refresh
(`packet_dispatch.rs:466–492,809`) also has a bounded current counterpart;
neither proves arbitrary chain prerequisites.

Original `quest/work.rs:1974–2086` and `:2747` protected valid work and put
deterministic turn-in/collection before autonomous roaming. Current routing
uses verified nearby turn-ins, authored hints, bounded local exploration and
the same safety/route validation for actual movement. Earlier quest 3096
arrival proved only that a route reached an authored hint; it did not prove
the NPC was located or the turn-in succeeded (see `QUEST_DECISION_REVIEW.md`).
Do not label an unsupported objective a historical regression merely because
the original could roam, fight a nearby mob, or visit the same coordinate.


On an owned objective route, a live available quest giver within normal
interaction range takes priority when the authoritative quest log has a
free slot. The worker stops; if it needs to turn, it rechecks capacity,
availability, and range after observing the turn. A full or unknown
journal, manual movement, combat, an eligible turn-in, unavailable status,
or an out-of-range giver does not trigger a detour.
