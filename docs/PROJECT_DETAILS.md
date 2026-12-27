# Project details

This page describes the current runtime and its main limits. The [README](../README.md) gives the quick start, [Running](../RUNNING.md) explains setup, and [Testing](TESTING.md) lists checks.

## Runtime flow

1. `wow-bot-supervisor` loads configuration, checks the AzerothCore services, starts a worker for each enabled account, and starts the proxy listeners.
2. `wow-proxy` owns the account's network session. It handles client and server frames, local chat commands, player handoff, and the headless connection.
3. `wow-tentacli-adapter` turns supported inbound WotLK packets and objects into observations. The proxy separately forwards successfully written local movement under its existing fences. `wow-state` uses shared reduction for the operational pose and retains movement provenance.
4. `wow-engine` selects mission work and validates each action against current state, permissions, ownership, and movement generations. The proxy checks those fences again before it sends gameplay packets.
5. `wow-navigation` uses AzerothCore map terrain and MMAP routes for ground movement. A controlled mover can use flight only when server state permits it.
6. The engine writes lane snapshots and transition records. `wowctl` reads these files for [offline reports](WOWCTL.md). Unix builds also provide a local operator socket. On Windows, use the [interactive supervisor terminal](WINDOWS.md) for control.

Static world data can guide a search. A live server observation must identify a creature, game object, or item before gameplay actions can rely on it or count quest progress. Fenced local movement advances operational navigation, not server-confirmed pose or gameplay credit.

## Shared state rules

Keep rules that apply across policies in the state types that own the data. `EntityState::is_dead` treats an entity as dead only when observed health is zero; missing health remains unknown. `EntityState::mark_dead` applies the shared synthesized corpse state and preserves a valid maximum-health value. Combat and quest policies use these shared rules so they do not interpret or update the same entity state differently.

Normal AzerothCore movement does not send an ordinary self-echo to the
originating session. Local written facing and movement therefore remain distinct
from genuine inbound evidence. Ordinary combat can use a current correlated
written-facing receipt for local revalidation; quest-facing confirmation and
actual gameplay outcomes retain their existing authoritative requirements.
See [facing and movement provenance](FACING_AND_MOVEMENT_DIAGNOSTICS.md#current-facing-and-movement-provenance)
for the source fields, fences, fallback outcomes, and verification limits.

## Current gameplay paths

- Quest work includes quest-giver discovery, quest accept, objective tracking, live target selection, movement, loot, and reward steps. Some quest types have specific handling, including Lazy Peons and the Eye of Acherus control sequence.
- The worker can pause bot control when the player takes control and can resume after the configured handoff conditions.
- Headless world entry installs a Quest mission after the server confirms entry into the world. On the supported AzerothCore WotLK Warden module, the proxy checks the downloaded module and answers known check types. Set `proxy.warden_client_image` to a local WoW 3.3.5a `Wow.exe` to answer memory checks. Unknown modules and checks end the session.
- The bot keeps server-observed gameplay state and the source-tagged operational movement pose in memory during a worker run. Logs and configuration persist. The optional dedicated durable memory backend can reload unexpired confirmed death-risk evidence after restart; it does not turn predicted movement or arbitrary learned facts into authority. See [bot memory status](../RUNNING.md#bot-memory-status).

## Equipment decisions

| Stage | Owner | Decision |
| --- | --- | --- |
| Observe | [Adapter](../crates/wow-tentacli-adapter/src/runtime.rs) and [state reducer](../crates/wow-state/src/reducer.rs) | Project skill ranks, inventory and equipped slots. An unknown slot cannot establish an empty hand. |
| Check eligibility | [Gear policy](../crates/wow-policy/src/gear.rs) | `equipment_blocker` checks class, level and learned proficiency. A missing skill in an incomplete list defers use. |
| Compare slots | [Gear policy](../crates/wow-policy/src/gear.rs) | `best_slot` compares the affected slots for owned gear, vendor offers, quest rewards and loot. A two-handed weapon can displace both hands. Missing glove details do not block a sword comparison. |
| Select | [Maintenance](../crates/wow-policy/src/maintenance/mod.rs) | Check backpack upgrades before spending. Within each source, a warrior with an empty main hand prioritizes an eligible main-hand weapon. Bag expansion retains precedence. |
| Validate and observe | [Action validation](../crates/wow-engine/src/action/validation.rs) and [lane engine](../crates/wow-engine/src/lane/engine.rs) | Recheck the action against current state. Compare the selected item with the later slot observation. |

Maintenance requires at least a 1% improvement for backpack gear and at least 5% for vendor gear. Exactly meeting either threshold qualifies, provided the score increases. The [spending and retry rules](WOWCTL.md#equipment-and-unarmed-warrior-recovery) apply separately. These choices do not grant skills or start a trip to a weapon trainer. A warrior with no usable weapon can remain unarmed.

### Specialization-specific gear weights

The shared eligible-slot comparison uses 30 class/tree profiles in
[gear_profiles.rs](../crates/wow-policy/src/gear_profiles.rs). The observed
active talent tree takes precedence; a compatible intended tree can guide
ranking before talents establish an active tree. Without either, the generic
class scoring fallback remains. Worn-item specialization inference keeps its
separate conservative evidence rules; these weights do not infer identity.

The numeric reference for most profiles is mod-playerbots WotLK
[weight-scale identities](https://github.com/mod-playerbots/mod-playerbots/blob/43b4ac6485330712854280fb476ba8fbf5188350/data/sql/playerbots/base/playerbots_weightscales.sql)
and [weight values](https://github.com/mod-playerbots/mod-playerbots/blob/43b4ac6485330712854280fb476ba8fbf5188350/data/sql/playerbots/base/playerbots_weightscale_data.sql),
pinned to commit `43b4ac6485330712854280fb476ba8fbf5188350` and normalized
by 50. Fury and tank-oriented Blood use the pinned WoWSims WotLK
[Fury](https://github.com/wowsims/wotlk/blob/563e4a08cb15729f1fdcbcf68e6d68224553bfef/ui/warrior/sim.ts)
and [tank Death Knight](https://github.com/wowsims/wotlk/blob/563e4a08cb15729f1fdcbcf68e6d68224553bfef/ui/tank_deathknight/sim.ts)
defaults normalized to Strength=2 and Stamina=2 respectively. Feral uses the
existing tank-oriented role. Below level 80, local conservative stamina,
appropriate intellect/spirit and primary-stat floors supplement the reference
weights. The existing armor, weapon, eligibility and improvement safeguards
still apply. These are ranking heuristics, not universally optimal stat weights,
cross-spec comparable scores or a cap-aware simulation of current talents,
encounters, buffs, resource use or hit/expertise caps.

For example, a Fire or Frost Mage favors a matching fixed school-damage
bonus; Intellect and ordinary spell power also contribute. The item query
retains authoritative OnEquip (trigger 1) spell IDs. The score uses the
strongest applicable fixed positive school-damage aura per item, with a
multi-school mask counted once. General raw spell power is additive.
The [generated gear aura catalog](../crates/wow-policy/data/gear-equip-auras.json)
contains 489 spell IDs extracted from the local build-12340 Spell.dbc and
SpellDuration.dbc, with their SHA-256 source digests. The
[generator](../tools/generate_gear_equip_auras.py) includes only known fixed,
permanent, unrestricted self school-damage effects. Unknown IDs, use/proc
effects and conditional/random effects receive no inferred school-damage
bonus. It does not model enchantments, gems, random suffixes or aura stacking.
See [the offline regeneration and regression checks](TESTING.md#gear-weight-regressions).

## Character development

For supported empty single-group characters with no explicit or saved choice,
current level 1–9 evidence can establish a stable first specialization
assignment. The worker persists it privately by server/character/class before
use. Established characters use observed invested points first; discriminating
fully observed gear may guide a compatible intended tree. The intention is
not the authoritative specialization and never grants combat or group
authority. Automatic spending remains opt-in and validates each exact next
point. See [configuration](CONFIGURATION.md#intended-specialization-and-automatic-first-assignment)
for the selection rules and limits.

## Checked ground travel

Ordinary supported ground travel uses a bounded executable horizon of up to
ten yards. The next horizon may be prepared in one background worker while
the current checked strip is still valid. At the actual contact the worker
revalidates the continuation against the accepted pose, current assets,
risk and history. A partial endpoint is not semantic arrival. Strict support,
grade and static collision are checked on each actual step, including short
surface-transition contacts and any admitted recovery. Current geometry can
guide a distinct departure around a stationary obstruction even when the
first segment heads away from the destination. See [local navigation vision](LOCAL_NAVIGATION_VISION.md).

## Class training

A nearby safe class trainer may receive one purchase at a time from its
current authoritative offer list. A paid completed purchase needs the
matching written request, observed learned spell and corresponding authoritative
money debit; free spells do not require a debit. A transport write alone is
not receipt evidence. The existing scoped continuation checks another eligible
spell before leaving a valid trainer; a definite non-write permits a new
eligible offer while an uncertain purchase cannot be repeated blindly.
Funds, level, prerequisites, current identity, stationary range and ownership
remain checked. Eligible affordable class training has priority over optional
gear spending; free equipment and essential maintenance remain separate.
A fresh authoritative type-0 class offer from the exact current nearby
trainer permits one immediate eligible purchase opportunity before unrelated
voluntary departure, independent of the ordinary two-second maintenance
poll. Before new voluntary departure, the existing class-training policy
can also request a list from a verified current nearby class trainer when
the list is missing and its existing query gate permits it. This does not
add a response wait; ordinary eligible work remains runnable. A late current
actionable list can cancel an unstarted stationary voluntary search or
approach plan with no dispatched physical move; it sends no STOP and retains
the logical objective for normal reselection. This includes a static
turn-in search with a known destination map, an authoritative completed
journal quest and QueryQuestGivers as its next action, but only when no
observed reward giver, reward dialog, priority quest/handoff, danger or
short recovery is active. A live reward-giver approach, pending accept or
reward transaction, physical movement, protected loot work or specialized
travel is not cancelled by this path. Pending quest confirmation, combat, cast activity, survival,
urgent maintenance, manual and group authority, current stationary range,
affordability and receipt gates still apply. An unavailable or ineligible offer does not block
other work. Levels 1–9 require the actual price without a minimum reserve;
level 10 and above retain the existing reserve. This does not change remote
trainer discovery or profession policy. Offline regression covers a level-3
character with 117 copper and a 10-copper offer; live purchase and departure
behavior require separate confirmation.

## Quest discovery

The [empty-journal search](QUEST_AUTONOMY.md#empty-journal-hub-search) uses static hints to choose a destination. The engine tracks checked hubs within the session. An observed quest offer and a later journal update provide separate evidence of availability and acceptance.

## Limits and verification

The project remains under development. Full class combat rotations, general quest-item use, group and raid automation, and battleground behavior are incomplete. Packet coverage and live tests do not cover every server event or quest. The Warden client covers the known AzerothCore WotLK module and check types; it does not claim support for other server variants.

Run the workspace checks in [Testing](TESTING.md), then use its live scenarios for the gameplay path you changed. A passing Cargo test shows that the checked code builds and its automated tests pass. It does not prove a full quest or account session works on a live server.

## Dependency note

The workspace uses vendored [Tentacli 16.0.0](https://github.com/tench-rt/tentacli/tree/v16.0.0) (upstream `8dc29b48`) through the local path dependency. See the [local patches](../vendor/tentacli/LOCAL-PATCHES.md). Tentacli still requires `binrw` 0.14, so `vendor/binrw-compat` provides that package interface by re-exporting `binrw` 0.15.2. `tools/check-binrw-future-compat.sh` makes the Rust lint that prompted this bridge an error during a workspace check.
