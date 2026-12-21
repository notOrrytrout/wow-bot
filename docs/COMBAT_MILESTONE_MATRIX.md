# Combat and progression milestone: source evidence

Baseline: current `23739dc`; historical gameplay checkout `d01d0de`. This is
a source comparison, not a matched replay or a live test. Historical class
paths are relative to `bot/src/combat/policy` unless noted. Current class
priorities live in `crates/wow-policy/data/combat-priorities.json` and run
through `combat::selector::select`, `check_spell_readiness`, and the
engine's typed action path. A catalog entry does not establish selection,
dispatch, cast completion, damage, or successful maintenance.

| ID / class | Historical behavior / source | Current baseline / limitation | Evidence and next owner |
|---|---|---|---|
| COM-WAR | `warrior.rs`: stance predicates, Warbringer and next-swing availability. | **Partial.** All three rage profiles include Heroic Strike. Selector chooses a known rank passing readiness; this alone does not establish queued-swing parity. | Known rank, rage, equipment, range, observed form, pending swing/cast result. Scout: matched rank and queued-result regressions. |
| COM-WLK | `warlock.rs`: range and survival branches, safe Life Tap. | **Partial.** Ranked offensive, pet and maintenance paths exist; no matched Life Tap/survival parity fixture reviewed. | Distinguish health, mana, active summon and target evidence. Scout. |
| COM-HUN | `hunter.rs`: active pet, distance and close-range escape. | **Partial.** Selector contains a melee preference and typed pet paths; escape parity unverified. | Range, target, pet state and form. Scout. |
| COM-ROG | `rogue.rs`: stealth opener and defensive paths. | **Partial.** Shared spell readiness and Rogue poison maintenance are present; opener sequencing unverified. | Observed stealth, combo points, weapon and aura. Scout. |
| COM-PAL | `paladin.rs`: class buffs, party tank and loose attacker branches. | **Partial.** Ranked offensive and generic observed group paths exist; no matched class tank/heal fallback replay reviewed. | Role, attacker, aura and equipment evidence. Scout. |
| COM-PRI | `priest.rs`: healer damage fallback and shadow policy. | **Partial.** Distinct offensive priorities, class buff maintenance and shared safety exist; healer fallback parity unverified. | Party role, target health, mana and aura evidence. Scout. |
| COM-MAG | `mage.rs`: defensive and specialization-specific branches. | **Partial.** Three mana priority lists, weapon fallback and water elemental maintenance exist; legacy defensive branching not matched here. | Specialization, cooldown, aura and health/mana evidence. Scout. |
| COM-DRU | `druid.rs`: cat and bear form predicates, role-aware feral branches. | **Partial.** Per-power feral priorities and form-aware readiness exist; no matched form-transition replay reviewed. | Current power type and observed form, not a cast acknowledgment. Scout. |
| COM-SHM | `shaman.rs`: nearby totem aura test and desired totem package. | **Partial.** Ranked attacks and weapon imbues exist; totem package parity unverified. | Totem/aura ownership, range, mana and target evidence. Scout. |
| COM-DK | `death_knight.rs`: diseases, runic power and role-specific branches. | **Partial.** Ranked attacks, rune/cost readiness and pet support exist; reference disease/tank branches not matched here. | Rune/role/target-owned aura evidence. Scout. |
| PRO-TAL | `bot/src/talents.rs`: historical talent logic; behavior not reclassified without matched evidence. | **Partial.** Baseline retains active talent group/ranks and can infer a specialization; active allocation parity unverified. | Observed group, rank/free points, pending and confirmed state. Atlas. |
| DIAG-COM | Historical policy decisions are source evidence, not a compatible retained snapshot schema. | **Improved (CLI boundary only).** Retained rotation, candidate, explicit rejection, resource, cooldown and explanation views expose evidence without recomputing policy. | Sage. Offline CLI tests cover legacy absence, stale snapshots, other lanes, rejected vs unknown, and pending vs confirmed. |

The class rows are bounded findings, not completeness claims. Integrations
and matched regression results belong to their owning helper's milestone
report. For older broad comparisons, see [legacy behavior](LEGACY_BEHAVIOR_AUDIT.md).

## Retained diagnostics

`wowctl --home DIR --lane 7 --offline combat explain --json` reads a
retained lane snapshot without a supervisor connection. The same evidence
is available in `combat rotation`, `combat candidates`, `combat rejected`,
`combat resources`, and `combat cooldowns`. Omit `--json` for indented output.
`combat rejected` only reports entries explicitly tagged rejected; unknown
candidate states aren't reclassified. If the publisher did not record candidate
evidence, `data` remains null; a recorded empty list remains empty. Snapshot
staleness belongs to the envelope, not a fabricated per-observation timestamp.
A dispatched action is not a confirmed result. Older snapshots and currently
unpublished optional fields do not establish a negative result.

**Verification boundary:** current observations from the scoped fixture are
synthetic. Independent client captures, authoritative live health/rage/swing
updates, and platform runs beyond Mini were not supplied to this audit.
The field views are offline-verified separately from their worker publisher.
Missing evidence remains unavailable, not an implicit rejection or parity claim.
