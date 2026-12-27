# Local verification

The [Windows workflow](../.github/workflows/windows.yml) checks native compilation, TOML decoding, the example roster, a saved movement report and release CLI startup. It also runs portable supervisor and worker lifecycle fixtures. It packages only the three programs, example settings, a revision file and the [Windows guide](WINDOWS.md). It does not connect to a realm. For an observer test see [movement quality](MOVEMENT_QUALITY.md).

Run the checks below after source or dependency changes. A successful build does not prove gameplay behavior against a live AzerothCore server.

The [offline engineering workflow](../.github/workflows/offline-engineering.yml) checks formatting and treats Clippy warnings as errors on Ubuntu. Run these checks from the repository root.

```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
tools/check-binrw-future-compat.sh
cargo test --locked -p wowctl -p world-knowledge-gen
```

The legacy Python checks can still be run separately as reference comparisons. They are not required to build or run the Rust CLI. The offline CLI CI matrix exercises the native tools on macOS, Linux, and Windows.

The workspace uses the path dependency `vendor/tentacli`, based on Tentacli 16.0.0 upstream revision `8dc29b48` with [local patches](../vendor/tentacli/LOCAL-PATCHES.md). If Cargo reports an adapter API mismatch, compare the adapter with the vendored source before changing the runtime interfaces.

The current lifecycle and data consistency repair has offline regression
coverage only; see the [audit repair summary](AUDIT_FIXES.md#current-lifecycle-and-data-consistency-repair)
for its boundaries and follow-up verification. The [lifecycle regression
follow-up](AUDIT_FIXES.md#lifecycle-regression-follow-up-2026-12-23) separates
historical integrated results from the focused and pending checks. The revised
Windows workflow has not yet run for this change set.

The most important regression areas are:

- an unexpected worker exit or control disconnect retires that lane without treating it as ready; healthy lanes continue. Headless sessions must not retain automation authority without a lane engine. Requested shutdown allows a bounded graceful child exit, retains cleanup failures in the final result, and reports forced cleanup as failure;
- worker action validation rejects stale state, mission, permission, worker, and ownership generations;
- proxy transport validation rejects stale worker, ownership, and movement generations;
- player attach/movement/detach changes only the player-control pause reason;
- reason-scoped updates preserve unrelated pauses, a contradictory update favors asserting the pause, and operator resume cannot clear independent safety, shutdown or human-control reasons (synthetic `wow-domain` pause-state tests);
- operator pause/resume admission rejects absent, closed or timed-out worker channels; a timed-out request is not delivered when queue capacity returns (`wow-supervisor` `control_service::tests`);
- configured sessions remain the sole writers of their authoritative upstream WorldSession;
- transparent sessions do not acquire local bot authority;
- reducer state changes only from `ProtocolObservation` input; local movement envelopes are fenced, source-labelled, and cannot grant server observation or quest authority;
- explicit leave or reauthentication closes session authority; a subsequent explicit entry clears previous-session observations and a world-change alone cannot reopen a closed session (synthetic `wow-state` reducer tests);
- action audit entries produce one terminal result per action; deferred work is not completed dispatch, and unavailable output produces explicit failure;
- expired, stale, duplicate or contradictory diagnostic receipts cannot alter newer requests; stale or incorrect handoff completion cannot clear the current player pause, and permission reporting uses the same authorization check as actual commands;
- protected paths and remote-memory configuration fail closed.

## Headless Warden live check

Set `proxy.warden_client_image` to a local WoW 3.3.5a `Wow.exe`. Enable Warden
on AzerothCore and start a headless account. The log must show `module
requested`, `module verified`, `hash verified`, `module initialized`, and
`checks answered`. Keep the account connected through several server check
rounds and confirm that the server does not kick it. An unknown module or
check must end the session with a clear error.

## Attended auto command

With an idle character, use `.bot on` and verify the mission stays idle. Use `.bot auto` in Say chat or `.bot auto <character>` in the supervisor terminal. Check for a Quest mission with automation enabled. The unattended default includes chat permission. Ordinary `.bot quest` keeps its existing permissions. Move manually and verify that the player takes control. After two seconds of inactivity, verify that bot control resumes. Use `.bot off` and verify that movement does not restart automation.

## Quest end-to-end smoke test

For the first autonomous quest test, place the configured character close enough to interact with an available quest giver, then run:

```text
.bot on
.bot quest
```

Expected diagnostics include, in order:

```text
mission installed in lane engine
quest scheduler requesting quest-giver statuses
validated gameplay action queued for proxy
bot gameplay packet transmitted            # opcode 0x417
quest scheduler opening authoritative quest giver
bot gameplay packet transmitted            # opcode 0x184
quest scheduler accepting authoritative quest offer
bot gameplay packet transmitted            # opcode 0x189
```

The proxy also sends in-game system notices for `.bot on`, `.bot off`, and mission changes.

This smoke path validates quest discovery/open/accept. Objective target selection and travel require additional authoritative object/objective projection; when that evidence is not available the lane must emit a `mission scheduler waiting` reason instead of silently idling.

## World-entry authority check

After login, verify that `authoritative world-entry observation received` appears before a non-idle mission begins acting.


## Quest lifecycle live test

For a configured character with at least one active incomplete quest, run:

```text
.bot on
.bot quest
```

The runtime log should progress through the applicable stages below rather than stopping silently:

1. `mission installed in lane engine`
2. `quest scheduler requesting authoritative quest definition` followed by opcode `0x05C` / decimal `92` when the active quest definition is not hydrated yet.
3. An `authoritative quest observation` containing `QuestDefinition`.
4. One of:
   - `quest scheduler grounded creature objective from live object state`
   - `quest scheduler grounded game-object objective from live object state`
   - `quest scheduler starting bounded objective-area travel`
   - `quest item objective using AzerothCore loot-source search hint`
5. During travel, `quest movement progress` appears at debug level. If a live target enters visibility, `live authoritative quest target superseded search-area movement` should appear.
6. Out-of-range interactions become `validated quest action handed off to owned movement work`, then `resuming quest action after movement`.
7. Item objective progress is driven by `InventoryCount` observations derived from owned live item/container objects.
8. Completed quests progress through `complete-quest`, optional `request-reward`, and `choose-reward` steps, with each step waiting for authoritative server follow-up.

If the bot reaches a static search coordinate without a visible target, the expected state is a single `mission scheduler waiting` reason stating that it is waiting for a live authoritative target. It must not continuously restart the same movement.


## Quest item and special-control live checks

For an item collection quest, verify that the worker log changes the authoritative inventory count only after the server exposes the owned item/container update. The bot may use static loot-source coordinates to search, but it must not claim collection progress from static data.

For a game-object gather objective, verify this sequence when applicable:

```text
static search hint -> live game object observed -> UseGameObject -> authoritative inventory/quest counter update
```

For the Death Knight Eye of Acherus quest path, verify that the log shows the quest-bound control object or controlled mover becoming authoritative, the controlled action bar being observed, and an applicable controlled spell being selected for a live marker. It must not issue a normal `Attack` against the objective marker. Controlled movement should preserve the server-observed flying movement flags.

For the Power Converters quest (10584), verify the setup object is activated first, the lane waits until an authoritative Electromental is visible, then uses the observed Protovoltaic Magneto Collector item instance on that creature. With no live target, it must not send item use. After item use, it must wait for authoritative quest progress before repeating.

For Inoculation (9303), verify the incomplete objective credit entry 16534 resolves to live target entry 16518 only through its grounded catalog rule. The lane must request missing item 22962 metadata and wait, use the authoritative item instance only when its template reports spell 29528, and refuse use when the observed template spell conflicts. After use, it must wait for objective progress on entry 16534.

Unresolved quest-item-use candidates remain negative tests: the scheduler must not infer an item action from item possession or static spawn data alone. It needs a grounded quest-item rule, a matching incomplete objective, a live target, and an authoritative item instance.
## Deterministic reuse acceptance checks

The OpenSpec now treats duplicate deterministic mechanics as a quality defect. During review, verify that mission-specific code delegates to the canonical subsystem instead of maintaining parallel implementations. In particular:

- quest travel uses the shared movement/navigation runtime and shared movement packet construction;
- quest gathering/loot uses the shared gather/loot mechanics;
- quest inventory progress uses the shared authoritative inventory-counting helpers;
- quest live-target selection uses the shared deterministic target selector with typed filters;
- quest objective and item-source searches use one arrival range and shared search movement setup; turn-in search keeps its separate range;
- ordinary and controlled-unit casts use the shared action-validation and WotLK cast encoder with typed mover context;
- fixed-slot quest objective comparison, hint lookup, and turn-in dialog progression are reusable helpers used both before and after movement/replanning.

If equivalent behavior is implemented twice, treat the path as incomplete until the duplication is consolidated or the semantic difference is represented by an explicit typed policy/variant and tests.


### Regression: grounded target movement must not self-cancel

When a live quest target is already grounded but out of range, `NeedsMovement` creates `ApproachGroundedTarget` work. The live-target takeover rule applies only to static `SearchArea` movement. The approach movement must continue until the interaction envelope is reached or another real fence/preemption occurs.


## Quest discovery distance and full bags

The offline quest-giver fixture checks that a visible NPC with confirmed quest
status at 106 yards is approached, not interacted with remotely. The approach
range is 120 yards; the nearby interaction and same-floor checks are unchanged.

The full-bag fixtures verify that authoritative zero free slots can trigger
cleanup before a loot error. A known usable bag goes into an empty bag slot
first. If space is still needed, ordinary junk comes first, then confirmed
class-incompatible, unenchanted common or uncommon gear. Active quest items,
unknown items, rare gear, and items usable after leveling or training stay out
of the latter sale category. No sale or inventory change is needed on a realm
to run these tests.

## Quest loot regression
For bot-owned loot tests, start `.log start` before `.bot on` so the action capture contains bot traffic. Verify one CMSG_LOOT opens the window, followed by CMSG_AUTOSTORE_LOOT_ITEM for returned slots and CMSG_LOOT_RELEASE, with no repeated CMSG_LOOT each scheduler tick.

## Movement/scripted quest regression tests

After `cargo test --workspace`, live-test these paths with action logging started before automation:

```text
.log start
.bot on
.bot quest
```

For unrouted ground quest travel, verify `quest movement progress` Z values follow AzerothCore `maps/` terrain and the player does not climb through empty space. For routed travel, verify Z follows the Detour/MMAP route surface, including when raw terrain disagrees. For Lazy Peons (5441), verify the bot sends targeted item use rather than `Attack` and waits for quest credit. For Death Comes From On High (12641), verify the control object is activated, a controlled mover becomes authoritative, movement uses controlled flight, and Siphon/controlled ability credit advances the quest.

## Shared spatial-precondition regression checks

Targeted actions must use the common spatial sequence rather than mission-specific positioning logic:

```text
range -> server-backed LOS recovery -> facing -> action
```

Regression coverage must verify:

- an out-of-range attack/cast/interaction produces shared owned movement work;
- an in-range target outside facing tolerance emits `MSG_MOVE_SET_FACING` through the normal movement encoder;
- the matching mirrored bot-facing packet is suppressed as bot feedback and does not trigger player takeover;
- an eligible correlated local combat-facing write releases only its own local revalidation gate, not server confirmation or a quest-facing wait;
- genuine inbound orientation samples alone qualify as authoritative facing evidence; a subsequent correction supersedes the local prediction;
- AzerothCore `SMSG_CAST_FAILED` reason 47 triggers deterministic LOS reposition through the shared movement controller;
- reasons 97 and 128 trigger shared move-closer / move-farther recovery;
- Lazy Peons, Eye of Acherus, combat, gathering, and future PvP callers reuse these mechanics rather than creating local range/facing/LOS implementations.

## Movement provenance regression checks

Run the local fixtures with the bot, realm, and database services stopped. These
commands exercise the wire roundtrip, proxy ownership/world fencing, local
player and bot poses, controlled mover identity, stale/out-of-order predictions,
server corrections, quest-facing conservatism, and the CLI evidence distinction.

```sh
cargo test --locked --offline -p wow-engine -p wow-proxy -p wow-state -p wow-control-proto -p wow-tentacli-adapter --lib
cargo test --locked --offline -p wowctl --bin wowctl --test diagnostics
cargo clippy --locked --offline --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

These are the affected offline suites, not a full workspace test run. The
[verification status](FACING_AND_MOVEMENT_DIAGNOSTICS.md#verification-status)
records the earlier bounded facing trial and the later offline-only provenance
change. A live provenance trial is still pending.

For a future approved live check, rebuild matching supervisor, worker and CLI
from the same revision. Compare ordinary combat turns, a quest-giver approach,
manual attached movement, a server-driven correction and any world/mover fence
change. Capture facing and movement reconciliation for the same run and lane.
For each facing attempt, distinguish the request, local write receipt, any
genuine inbound orientation, terminal outcome, and a separate later gameplay
result. Expect eligible written-combat revalidation not to wait for a routine
own-facing echo. Do not label `written_fallback` a server confirmation. For
movement, distinguish projected operational progression and arrival from actual
inbound server pose evidence. Quest or loot progress requires matching server
events. An absent echo is unknown, not proof of rejection. End the bounded
trial and stop the bot normally before reviewing the saved evidence.

## Survival engagement and headless default regression checks

- NPC `UNIT_FIELD_TARGET` = player GUID: bot must defend even when mission did not pull it.
- NPC target = online group member: bot may defend through the same shared combat selector.
- Player entity target = bot without PvP authority: bot must not auto-attack.
- Survival attacker appears during quest movement: voluntary movement is fenced/stopped and survival response owns any required approach/facing.
- Survival target dies/despawns: survival movement/action ceases and prior mission replans from current authoritative state.
- Successful headless authoritative world entry: supervisor receives fresh Quest mission and bot ownership request without local chat commands.
- Pre-world-entry/Warden failure: no Quest work becomes runnable merely because an upstream socket exists.

## Idle-resume supervisor failure regression

The configured-session actor tests cover both outcomes after the player idle window:

- When the supervisor accepts the pause-clear request, the actor clears the idle-resume arm and publishes bot ownership.
- When the supervisor is unavailable, the actor keeps resume armed, returns ownership to the player, and does not publish bot ownership. Retry delay increases from one second to a 30-second cap.

The actor must not log a successful bot resume until the supervisor accepts the resume request.

## Multi-level MMAP vertical authority regression

For a ground route through a cave, bridge, building, tunnel, ramp, dungeon, or other stacked geometry:

1. Start a quest/travel action whose Detour route crosses a walkable layer whose Z disagrees with raw `maps/` terrain at the same X/Y.
2. Confirm route execution continues on the MMAP/Detour corridor instead of immediately failing with `FloorDiscontinuity` because of the unrelated terrain layer.
3. Confirm movement remains on the connected route surface through polygon boundaries; it must not snap to a floor above/below merely because that raw terrain height is numerically available.
4. Confirm standalone unrouted terrain sampling retains its own height behavior. Engine-owned ordinary ground travel requires MMAP coverage and fails closed on unsupported or unsafe discontinuities.
5. Confirm server-authorized flight still advances in explicit 3-D and is not terrain-clamped.

The cave turn-in regression that motivated this check previously selected a valid long MMAP route but failed its first execution step when raw terrain Z disagreed with the interior corridor. A successful run should show route progress rather than repeated identical turn-in work with immediate `FloorDiscontinuity`.

## Checked ground and vision regressions

Use the current revision's deployed asset test fixtures separately from the
default workspace suite. Set `WOW_TEST_DATA` to the actual local AzerothCore
data root. The following are offline, ignored-by-default tests:

```sh
export WOW_TEST_DATA=/path/to/azerothcore/data
cargo test --locked -p wow-engine --lib turning_departure_actual_stationary_objectives_use_checked_onward -- --ignored
cargo test --locked -p wow-engine --lib cave_necessary_retreat_actual_worker_prepares_two_distinct_successors -- --ignored
cargo test --locked -p wow-engine --lib rolling_horizon_actual_engine_replays_two_indoor_alternates -- --ignored
cargo test --locked -p wow-engine --lib durnan_from_ -- --ignored --test-threads=1
cargo test --locked -p wow-engine --lib marryk_from_clean_headless_observed_giver_paced -- --ignored
cargo test --locked -p wow-engine --lib diagnostic_griknir_cave_hydrated_speed_paced_typed_recovery -- --ignored
cargo test --locked -p wow-engine --lib stalled_repair_uses_distinct_verified_opening_then_yields_when_consumed
```

The fixtures drive actual engine/planner code with modeled current receipts
and local extracted assets. They do not use a realm. Check strict actual
step evidence, no invalid reversal or repeated obstruction, immutable
semantic destination, typed recovery and current receipt handling, and the
appropriate completion envelope. An ignored test is not a pass. Report
individual fixture failures and the exact tested revision; do not infer
successful server quests from reaching an offline approach.

The necessary-retreat fixture uses both recorded blocked cave approach
goals with actual deployed assets and paced modeled receipts. Each case
checks 31 movement steps, about 16.4 yards of strict progress, one necessary
reversing step followed by two distinct nonreversing strips, and no
additional STOP after the mandatory prior stop. First usable recovery took
approximately 6–9 seconds in the tested fixture; the result is local
progress, not full cave arrival or a server quest result. A preceding
proactive-contact diagnostic produced positive geometry evidence but did
not have sufficient lookahead headroom and was not implemented. It is not
part of this production change. Separate Coldridge navigation experiments
are not included in this revision; an interim unassisted quest 2160 reward
does not establish efficient routing or acceptance of those experiments.

For live acceptance on an approved private realm, verify each requested
quest's actual server credit or reward outcome separately. When comparing
client rendering with upstream movement, capture downstream visual splines
and manual takeover latency as well as START_FORWARD, HEARTBEAT and STOP.
Do not use successful transport alone as proof of animation, server pose,
inventory receipt or quest completion.

## Character development regressions

The current assignment policy uses authoritative level 1–9, empty single
active-group evidence and fully observed worn templates. Verify stability
across a fresh store and restart, realm/character/class isolation, no random
assignment at level 10 or above, explicit configuration and actual talent
precedence, unknown/corrupt storage, ambiguous gear and manual/dual-tab
safeguards. Offline tests include:

```sh
cargo test --locked -p wow-infra --lib durable_choice_is_scoped_and_stable_and_roughly_uniform
cargo test --locked -p wow-engine --lib development_under_ten_persists_and_reconnect_never_rerolls
cargo test --locked -p wow-policy --lib worn_tree_uses_independent_discriminative_items_and_never_equipment_quality
cargo test --locked -p wow-engine --lib talent_progression
```

These checks exercise local data and synthetic observations. Do not infer a
live talent allocation, spellbook transition or client behavior from their
results. A separate authorized test must check the actual newer server rank
and points after opt-in spending.

## Attended idle request filtering

Offline proxy checks verify exact AFK chat and ordinary sit layouts, current
attended bot ownership and stale writer/epoch/manual-revision rejection:

```sh
cargo test --locked --offline -p wow-proxy --lib attended_client_idle_filter
```

During a separately authorized attended session, verify that actual client
AFK/sit requests are suppressed only while bot-owned, without dropping stand
or genuine server state updates. Confirm manual AFK/sit still passes through
after takeover or explicit manual-off, and that typed bot posture/rest is
unchanged. The prior capture contained client stand feedback but no sit
request; the offline checks do not establish the client's live behavior.

## Cast occupancy and nearby trainer discovery regressions

Check current own noninstant pending and active cast/channel evidence, exact
outcomes, unrelated observation rejection, bounded expiry, ordinary movement
and facing admission, valid route retention, and authorized recovery STOP.
Verify that fresh verified nearby class-list discovery needs no new response
wait; a delayed affordable exact class offer may replace only undispatched
stationary voluntary route planning, preserving quest and receipt priority.
The late-list fixture includes an authoritative completed quest 282 static
turn-in search with QueryQuestGivers continuation and no observed reward
giver; it verifies the immediate eligible buy, no STOP and retained work ID.
Live giver approaches, active reward dialogue, pending accept, acquisition
and a dispatched move remain negative controls. Offline focused checks include:

```sh
cargo test --locked --offline -p wow-engine --lib own_cast_pending_scope_rejection_expiry_and_instant_do_not_hold_movement
cargo test --locked --offline -p wow-engine --lib own_noninstant_cast_occupies_ordinary_movement_until_exact_outcome
cargo test --locked --offline -p wow-engine --lib fresh_class_offer
```

These focused checks do not establish live cast execution or successful
purchases. The separate cave approach investigation remains diagnostic-only;
it has not changed production route selection.

## Gear weight regressions

Check all 30 tree profiles, split rating channels, leveling floors, equipment
eligibility and shared owned/vendor/reward comparison. The school-damage
tests check actual catalog spell IDs, matching Fire and Frost preferences,
raw spell power, unknown IDs and conservative non-stacking behavior.
For offline checks:

```sh
cargo test --locked --offline -p wow-policy --lib gear
python3 -m unittest discover -s tools/tests -p test_generate_gear_equip_auras.py
```

The checked-in aura catalog contains 489 build-12340 spell IDs, generated
from the exact Spell.dbc and SpellDuration.dbc whose digests are stored in
the artifact. To reproduce without modifying the checked-in file, use the
actual local DBC directory and a temporary output path:

```sh
python3 tools/generate_gear_equip_auras.py /Volumes/SSD/WoWDev/azeroth-server/data/dbc /tmp/gear-equip-auras.json
cmp crates/wow-policy/data/gear-equip-auras.json /tmp/gear-equip-auras.json
```

The generator accepts the DBC directory and output path as positional
arguments. For an intentional catalog refresh, use the repository catalog
path as the output and review the source digests and record changes; do not
copy this catalog from an unrelated client build. The extraction and policy
tests do not prove an actual equipment bonus, upgrade or damage output on a
live server. Verify the subsequent authoritative equipment observation
during separately authorized server-connected tests.

## Unarmed warrior

Run `cargo test --locked -p wow-policy -p wow-engine -p wowctl -- unarmed_ equipment_views` offline. The synthetic case starts with empty slot 15, sword 49778 and skill 43. It checks missing skill evidence, confirmed absence, owned gear, vendor alternatives, the spending reserve, delayed equipment, unrelated missing metadata and an update to skill 55. The history fixture distinguishes selection from slot evidence. No realm is needed.

For an approved private test, record the initial equipment and proficiency views before changing the character. If an eligible backpack sword exists, check the later slot 15 observation. With an empty wallet, verify that gear selection does not request a purchase. Do not infer training or equipment success from a command receipt.

## Player movement handoff

On an approved private realm, use a second observer near a populated area. Start a short route with the player attached. Take control during a turn and stop moving. Check that nearby NPCs remain visible and that the next bot spline starts from the updated position. Repeat across a server correction and a map transfer. Check that NPC motion does not cancel the player spline.

Compare inbound server player positions with the observer and the local view.
For both bot and accepted manual-player movement, a written local prediction
supports operational pose continuity, not server-confirmed arrival. AzerothCore
normally excludes the originating player from ordinary movement broadcasts;
record missing confirmations as unknown. Use the provenance and projected/observed
evidence fields rather than inferring server acknowledgment from the visual result.
