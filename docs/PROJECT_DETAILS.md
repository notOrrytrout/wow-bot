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
- The bot keeps server-observed gameplay state and the source-tagged operational movement pose in memory during a worker run. Logs and configuration persist, but learned gameplay memory is not connected to mission behavior after a restart.

## Equipment decisions

| Stage | Owner | Decision |
| --- | --- | --- |
| Observe | [Adapter](../crates/wow-tentacli-adapter/src/runtime.rs) and [state reducer](../crates/wow-state/src/reducer.rs) | Project skill ranks, inventory and equipped slots. An unknown slot cannot establish an empty hand. |
| Check eligibility | [Gear policy](../crates/wow-policy/src/gear.rs) | `equipment_blocker` checks class, level and learned proficiency. A missing skill in an incomplete list defers use. |
| Compare slots | [Gear policy](../crates/wow-policy/src/gear.rs) | `best_slot` compares the affected slots for owned gear, vendor offers, quest rewards and loot. A two-handed weapon can displace both hands. Missing glove details do not block a sword comparison. |
| Select | [Maintenance](../crates/wow-policy/src/maintenance/mod.rs) | Check backpack upgrades before spending. Within each source, a warrior with an empty main hand prioritizes an eligible main-hand weapon. Bag expansion retains precedence. |
| Validate and observe | [Action validation](../crates/wow-engine/src/action/validation.rs) and [lane engine](../crates/wow-engine/src/lane/engine.rs) | Recheck the action against current state. Compare the selected item with the later slot observation. |

Maintenance requires at least a 1% improvement for backpack gear and at least 5% for vendor gear. Exactly meeting either threshold qualifies, provided the score increases. The [spending and retry rules](WOWCTL.md#equipment-and-unarmed-warrior-recovery) apply separately. These choices do not grant skills or start a trip to a weapon trainer. A warrior with no usable weapon can remain unarmed.

## Quest discovery

The [empty-journal search](QUEST_AUTONOMY.md#empty-journal-hub-search) uses static hints to choose a destination. The engine tracks checked hubs within the session. An observed quest offer and a later journal update provide separate evidence of availability and acceptance.

## Limits and verification

The project remains under development. Full class combat rotations, general quest-item use, group and raid automation, and battleground behavior are incomplete. Packet coverage and live tests do not cover every server event or quest. The Warden client covers the known AzerothCore WotLK module and check types; it does not claim support for other server variants.

Run the workspace checks in [Testing](TESTING.md), then use its live scenarios for the gameplay path you changed. A passing Cargo test shows that the checked code builds and its automated tests pass. It does not prove a full quest or account session works on a live server.

## Dependency note

The workspace pins [Tentacli 16.0.0](https://github.com/tench-rt/tentacli/tree/v16.0.0) at the exact `8dc29b48` revision. Tentacli still requires `binrw` 0.14, so `vendor/binrw-compat` provides that package interface by re-exporting `binrw` 0.15.2. `tools/check-binrw-future-compat.sh` makes the Rust lint that prompted this bridge an error during a workspace check.
