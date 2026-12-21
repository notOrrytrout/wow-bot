# Historical feature audit

> This audit describes the revisions named below. For subsequent behavior, see the [change record](TRACEABILITY.md#equipment-and-quest-discovery-change-record). The original findings remain tied to their baseline.

Compared the actual additions in these ten commits with local baseline
`8dd6a7c`. This is static source evidence, not a live validation or authorization
to restore archived code. “Improved” means a broader or more tightly gated
current implementation, not better measured gameplay performance.

| Historical delta (file in that commit) | Status at baseline | Current evidence and scope |
|---|---|---|
| `0026e67`: same-map corpse routing, living hostile guard, bounded reclaim retries in `crates/wow-engine/src/lane/engine.rs` | **Improved** | `engine.rs:3856–3890,10407–10429` retains map/retry gates; `engine/survival.rs:591–638` gates corpse movement/reclaim. Current death flow also supports observed self-resurrection rather than retrying reclaim blindly (`engine.rs:3812–3844`). |
| `d02a85e`: reserve mana before ordinary rotation casts, including interrupt and larger emergency healer reserve in `crates/wow-policy/src/combat/selector.rs` | **Present** | `selector.rs:284` defines the reserve; ordinary selectors apply it at `:100,225,258,538`. This is resource reservation, not threat-table/taunt assignment. |
| `0c606b2`: known hunter pet-state gates for calling an absent pet and reviving a dead pet, in `crates/wow-policy/src/maintenance/mod.rs` | **Improved** | `maintenance/mod.rs:353,1960` connects hunter care to maintenance; tests at `:3671–3728` distinguish unknown, absent, and dead. `engine/companion_recovery.rs:23+` adds separately gated runtime recovery. |
| `96b8122`: legitimate utility-cast preemption, authorized dispels, hostile owned buff checks, and crowd-control refresh ownership in `crates/wow-policy/src/combat/selector.rs` | **Present** | `selector.rs:488,585+` invokes utility selection before normal damage; tests at `:1181–1360` document representative boundaries. No claim that arbitrary group interrupt/CC ownership is implemented. |
| `05dd2ce`: Detour local mesh surface probes with missing/stale/unsafe-drop checks in `crates/wow-navigation/src/detour/vision.rs` and `src/controller.rs` | **Present** | `controller.rs:579–599` validates local geometry through the Detour cache's `local_geometry_sample` (`detour/cache.rs:147`). Missing mesh evidence is not proof that a segment is safe. |
| `dc8bb6b`: online observed follow anchor, same-map spacing and encounter preemption in `crates/wow-policy/src/group/follow.rs`, with lane caller in `crates/wow-engine/src/lane/engine.rs` | **Improved** | `group/follow.rs:18+` retains anchor policy; `engine.rs:3497,3666+` uses observed group information and the current movement owner. Does not imply arbitrary raid formation/scheduling. |
| `6a28f3a`: authorized gather/grind target selection, fishing cast and nearby bobber interaction in `crates/wow-engine/src/lane/engine.rs` | **Improved / obsolete wire forms** | `engine.rs:2819,2944` retains grounded gather/grind selection; `engine/fishing.rs:46+` uses a distinct observed bobber lifecycle. The historical generic `Gather` command for gathering/bobber should not be reintroduced as a substitute for typed actions. |
| `0159698`: authoritative chosen primary skills and catalog trainer hints in `crates/wow-policy/src/gathering/professions.rs`; recipe rank/material regression in `gathering/crafting.rs` | **Improved** | `professions.rs:58,155,366` retains observed ranks and bounded trainer hints with explicit selection; `engine/crafting.rs:210+` has actual authorized one-recipe dispatch and completion evidence. This historical commit did not itself include a crafting worker. |
| `26f961b`: battleground state-gated action flow and free-text Goal restricted to grounded active quest work in `crates/wow-engine/src/lane/engine.rs` | **Improved** | `engine.rs:2972,3362` separates battleground lifecycle and combat; `:3416–3430` still defers ungrounded Goal text or offers outside active work. No unrestricted goal planner implied. |
| `4691506`: guarded deterministic greeting/thanks policy and suppression tests in `crates/wow-policy/src/dialogue/social.rs` | **Partial (policy retained; no runtime caller found)** | `social.rs:19,35` still defines it. A workspace search for `social::reply` and `SocialReplyContext` returned only its policy/tests. This is not evidence of authorized live replies; no automatic reply behavior added. |

## Offline survival visibility

The CLI can read the worker's recorded assessment, threats, candidate escape
routes, living/death recovery (when present), and companion observation.
Use `wowctl survival flee|recovery|pet|decisions` with explicit lane and,
for archived runs, `--offline --run RUN_ID`. Existing `survival status`,
`threats`, `explain` and `escape-routes` use the same evidence distinctions.
Missing, default/unassessed, or old fields are not proof of safety; decisions
are a bounded historical record, not evidence that an action applied.

## Verified restoration in this milestone

- The scheduler no longer lets an optional debug wait block confirmed death
  recovery or a directly observed urgent attacker. Explicit pause and state
  authority gates are still checked first. Death clears transient quest
  interaction and loot work without clearing the quest journal or mission.
- An owned retreat can now yield to defense when the remaining encounter is
  assessed as manageable with adequate observations. Incomplete owner or remaining-attacker
  evidence and ongoing danger retain the existing escape behavior. Existing
  route and step safety checks, bounded replanning, and pet recall gates stay.
- An incoming third-party resurrection offer has no supported authoritative
  observation and response in the current unchanged proxy. Do not confuse it
  with server-selected self-resurrection or stock spirit-release and reclaim.
  Historical corpse-safety changes do not implement an offer handshake.
- No generalized hazard feed or per-threat source clock is established in
  the current observation contract. Empty observed threats and an unknown or
  unassessed encounter are not interchangeable.
