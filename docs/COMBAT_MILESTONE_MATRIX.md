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
| COM-WAR | `warrior.rs`: stance predicates, Warbringer and next-swing availability. | **Partial.** All three rage profiles include Heroic Strike. Heroic Strike and Cleave ranks share an offline-tested queue guard; only Heroic Strike is in the ordinary rotation. | Known rank, rage, equipment, range, observed form, pending swing/cast result. Scout: matched rank and queued-result regressions. |
| COM-WLK | `warlock.rs`: range and survival branches, safe Life Tap. | **Partial.** Ranked offensive, pet and maintenance paths exist; no matched Life Tap/survival parity fixture reviewed. | Distinguish health, mana, active summon and target evidence. Scout. |
| COM-HUN | `hunter.rs`: active pet, distance and close-range escape. | **Partial.** Selector contains a melee preference and typed pet paths; escape parity unverified. | Range, target, pet state and form. Scout. |
| COM-ROG | `rogue.rs`: stealth opener and defensive paths. | **Partial.** Shared spell readiness, poison maintenance, and the verified Cheap Shot quest opener are present. Rear openers remain deferred. | Observed stealth, combo points, weapon and aura. Scout. |
| COM-PAL | `paladin.rs`: class buffs, party tank and loose attacker branches. | **Partial.** Ranked offensive and generic observed group paths exist; no matched class tank/heal fallback replay reviewed. | Role, attacker, aura and equipment evidence. Scout. |
| COM-PRI | `priest.rs`: healer damage fallback and shadow policy. | **Partial.** Distinct offensive priorities, class buff maintenance, and guarded Discipline tank shielding exist. Full healer fallback parity remains open. | Party role, target health, mana and aura evidence. Scout. |
| COM-MAG | `mage.rs`: defensive and specialization-specific branches. | **Partial.** Three mana priority lists, weapon fallback, water elemental maintenance, and stock mana gem recovery exist. Evocation and legacy defensive branching remain open. | Specialization, cooldown, aura and health/mana evidence. Scout. |
| COM-DRU | `druid.rs`: cat and bear form predicates, role-aware feral branches. | **Partial.** Per-power feral priorities and form-aware readiness exist; no matched form-transition replay reviewed. | Current power type and observed form, not a cast acknowledgment. Scout. |
| COM-SHM | `shaman.rs`: nearby totem aura test and desired totem package. | **Partial.** PvE support totems now use confirmed slot state; offensive totems and coverage-aware replacement remain unported. | Totem/aura ownership, range, mana and target evidence. Scout. |
| COM-DK | `death_knight.rs`: diseases, runic power and role-specific branches. | **Partial.** Single-target openings, own-disease refresh, self-sustain and guarded Pestilence are covered. Full tank behavior remains open. | Rune/role/target-owned aura evidence. Scout. |
| PRO-TAL | `bot/src/talents.rs`: historical talent logic; behavior not reclassified without matched evidence. | **Partial.** Baseline retains active talent group/ranks and can infer a specialization; active allocation parity unverified. | Observed group, rank/free points, pending and confirmed state. Atlas. |
| DIAG-COM | Historical policy decisions are source evidence, not a compatible retained snapshot schema. | **Improved (CLI boundary only).** Retained rotation, candidate, explicit rejection, resource, cooldown and explanation views expose evidence without recomputing policy. | Sage. Offline CLI tests cover legacy absence, stale snapshots, other lanes, rejected vs unknown, and pending vs confirmed. |

The class rows are bounded findings, not completeness claims. Integrations
and matched regression results belong to their owning helper's milestone
report. For older broad comparisons, see [legacy behavior](LEGACY_BEHAVIOR_AUDIT.md).

For the revision-specific machine-readable stage and evidence index (baseline
`b26ecb9`), see the
[development inventory](development-coverage.json) or run
`wowctl development coverage --json`. The comparison below preserves
historical context and does not imply a newer verification result.

## Current voluntary combat continuity

The current shared solo quest/field encounter lifecycle retains the selected
living target across cast completion and global cooldown rather than selecting
a new voluntary target simply because the cast ended. See
[voluntary combat continuity](QUEST_AUTONOMY.md#voluntary-combat-continuity)
for scope, bounded no-progress and authority rules. This is a shared scheduler
change, not completion of a class rotation or proof of live combat performance.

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

### Which command to use

| View | Retained evidence |
|---|---|
| `combat rotation` | Policy stage, selected candidate, candidates considered, decision and fallback reasons. |
| `combat candidates` | The candidate evidence actually recorded by the worker, not a reconstruction from known spells. |
| `combat rejected` | Only explicitly rejected candidates, with their recorded reasons. |
| `combat resources` | Observed health and power plus any separately published resource evidence. |
| `combat cooldowns` | Recorded spell cooldowns plus any separately published readiness evidence. An omitted cooldown is not proof that a spell is ready. |
| `combat explain` | Rotation, available context, pending action, and last confirmed result. Planned, dispatched, and confirmed events are not interchangeable. |

For example, add `--home DIR --lane 7 --offline --json` to any of these
views to inspect that lane's retained file. Use the matching `--run` if a
run identifier is known. Old and partial records may lack every rotation
field; no new game action is issued to fill those gaps.

`wowctl talents status` and `wowctl talents explain` read the retained
progression state and its provenance. `talents build`, `available`,
`next`, and `validate` show only the corresponding published evidence;
`talents history` reads bounded retained progression-result events for the
selected lane and run. It is not a complete allocation ledger; older runs may
have no such events. The status/explain snapshot shows only the latest
recorded result. These commands are
read-only and cannot authorize or spend points. Verify the lane, run,
and freshness before trusting an old snapshot; unknown free points and
known zero spendable points are different states.

### Character-development configuration

The implemented opt-in belongs under `runtime_tuning.character_development`:

```toml
[runtime_tuning.character_development]
auto_talents = false
# specialization_tree = 0
```

The default is off. `specialization_tree` is a numeric
class-local tree index (0–2), not a spell ID or a talent rank. Leave it
unset unless a reviewed build exists and that tree is compatible with
the observed character. Existing authoritative character choices take
precedence; missing, incompatible, or stale observations must not
trigger allocation. Neither setting requests a respec or authorizes
overwriting existing talents. A proposed rank and a dispatched request
are not confirmation: fresh observed rank in the same character, world
entry, and talent group is the relevant evidence.

The current specialization preference is distinct from observed talents. See
[character development settings](CONFIGURATION.md#intended-specialization-and-automatic-first-assignment)
for first assignment, persisted identity and worn-gear inference.

The matrix and fixtures establish bounded offline behavior only, not
live realm confirmation, client UI parity, universal specialization
coverage, or permission to start the bot or a server.

### Reviewed builds and remaining class gaps

All 30 historical builds now pass 71-point simulations. Stock build 12340
has two dangling prerequisite IDs, 1409 (Retribution Paladin) and 1994
(Frost Death Knight). The reviewed metadata keeps the raw references, but
the stock planner matches AzerothCore: a prerequisite lookup that finds
no row is not enforced. The exemption applies only to those reviewed
missing references; real prerequisites still apply and other missing
references fail closed. The simulation verifies each rank, tier, real
prerequisite, confirmation delta, and retained specialization. This is
offline evidence, not a live allocation result.

The scoped combat changes cover Warrior Execute (target aura, stance,
weapon and rage checks), in-range ready low-health Warlock Death Coil,
petless Hunter close-range melee, and Rogue Eviscerate at four or five
observed points on the current target. The following still need matched
evidence or behavior tests before claiming parity:

- **Warrior:** Charge, Intercept, Warbringer, stance transitions, and
  breadth of tank behavior still need matched coverage.
- **Warlock:** in-combat Life Tap, custom health costs, and Drain Soul XP eligibility.
- **Rogue:** reliable target-facing provenance for rear openers and automated stealth entry.
- **Paladin and Priest:** seal/blessing choice, wider shield roles, and heal fallback parity.
- **Mage and Druid:** Evocation/channel cancellation and form/HoT sequencing.
- **Shaman:** offensive totems, group coverage and replacement of still-active totems.
- **Death Knight:** wider proc state, full disease-dependent ordering, and tank behavior; narrow Glyph of Disease refresh is covered below.

Verified source support for shared interrupts, heals, owned DoTs,
resources, forms, reagents, runes and all ten class priority sets is not
the same thing as a full legacy class port.

### Follow-up: Life Tap, Overpower, and Shaman totems

- **Life Tap** uses a bounded stock WotLK/AzerothCore health debit for each
  known rank. It runs only in eligible out-of-combat maintenance at 35% mana
  or less and retains at least 60% health after the maximum debit. Another
  attempt needs a newer observation with both health and mana changed in
  the same player/world scope, plus the retry interval. A dispatch alone is
  not evidence of a successful tap.
- **Overpower** accepts a fresh dodge window on the actual target or a live
  self-applied Taste for Blood proc. Both still require ordinary readiness
  and known hostile range; successful same-player casts consume the old
  evidence. Learning the talent alone does not make Overpower available.
- **Shaman totem tracking** uses the current player’s server slot updates
  and matches removals to the exact totem. Visibility loss alone does not
  establish removal. In `wowctl --lane 1 combat explain --json`,
  `observed_totems` shows the four slots in the retained snapshot. A null
  slot means no currently supported creation evidence. The separate
  `last_confirmed_vacant` list is the last slot evidence, not proof that a later
  unconfirmed request never landed.

The fixtures are offline; no live cast, totem deployment, or restart is
part of this verification.

### Follow-up: support totem deployment and disease-aware combat

- **Shaman support totems** can place one known passive Fire, Earth, Water,
  or Air totem at a time during grounded PvE quest combat. The policy uses
  the observed specialization, checks for the appropriate carried totem or
  Earthen Ring relic, retains 30% mana after the modeled cost, and yields to
  interrupts, emergency actions and manual control. It never replaces an
  active totem just because it is out of view. An unknown reconnect slot
  remains unknown until the game provides evidence, such as the local
  player's successful Totemic Recall, a confirmed cross-map transfer,
  or a previously observed totem's expiry or removal. A request without a
  reply is not a new vacancy. Another placement also needs changed mana
  evidence, and ordinary combat continues while a slot is unconfirmed.
- **Death Knight** can refresh its own timed Frost Fever or Blood Plague
  near expiry with ready runes and confirmed range. Death Strike can outrank
  ordinary damage at 55% health or lower if its melee target still has the
  Death Knight's own live disease. Another caster's disease, unknown aura
  ownership or duration, and a queued cast do not qualify.

### Follow-up: single-target Death Knight openings

- The ordinary quest combat path can give Icy Touch and Plague Strike one
  opening opportunity each on an already-engaged hostile NPC with enough
  health left to make the disease useful. It checks stationary/on-foot state,
  known range, runes, cooldowns, and spell requirements; interrupts, healing,
  control, self-sustain and observed-disease refresh keep their priority.
- An observed own or unattributed disease with unknown duration is preserved.
  If no aura packet arrives, a queued opener counts against its preference
  budget, not as proof that the disease landed. Visibility loss and silence
  do not rearm it. Observed target death or a new world scope clears the
  relevant budget. The normal rotation can still use these spells as damage
  when appropriate; the opening policy does not initiate a pull.
- Offline mission-tick fixtures cover Icy Touch, Plague Strike, then ordinary
  combat without an aura reply, plus manual control, range and target scope.
  No live fight was run.

### Follow-up: bounded Pestilence

- Stock Pestilence (50842) can spread a still-live, player-owned Frost
  Fever or Blood Plague from the current PvE target. It needs at least one
  useful secondary target within the unglyphed 10-yard base radius and ready
  runes. It never moves or turns to force the cast.
- The safety scan uses the stock maximum 15-yard radius (including Glyph
  of Pestilence), each observed unit's server combat reach, and two extra
  yards of position padding. An observed idle or neutral unit, possible PvP
  target, crowd control, unclassified debuff, or unknown unit geometry
  inside or relevant to the scan defers the cast. This scan is not a
  guarantee about units the client hasn't observed or custom spell data.
- The engine records possible recipient/disease pairs on a queued
  request and waits for authoritative aura evidence for actual effects.
  Silence does not rearm an initial attempt. Single-target fighting
  continues when the area cast is unavailable. Primary-target glyph
  refresh is not a separate automation in this change.

### Follow-up: Rogue opener, Discipline shield, and Mage recovery

- **Rogue:** Cheap Shot is an ordinary out-of-combat Quest/Goal opener
  for an already-stealthed, stationary Rogue facing a safe, reachable
  NPC pull. Normal energy, weapon and spell readiness still apply. One
  queued Cheap Shot holds the opener until new stealth evidence; the
  ordinary rotation is not held by silence. No rear-arc inference,
  automated stealth or chase is added.
- **Discipline Priest:** An assigned healer can shield an explicitly
  assigned, online tank in combat at up to 70% health once range and full
  aura evidence are known. Existing self-heals and legal direct heals
  for allies at 45% health or less take precedence. An active shield or
  Weakened Soul blocks the cast. After a queued attempt, a newer full
  aura observation or the observed removal of Weakened Soul is needed
  along with the retry interval.
- **Mage:** After existing food/drink checks, a safe out-of-combat Mage
  at 20% mana or less can use the strongest validated stock mana gem in
  an owned base-backpack slot. A two-minute category guard and changed
  observed mana are needed before another automatic use. An explicit
  operator item action keeps its ordinary slot and instance validation.
  Evocation remains deferred until channel interruption can safely yield
  to an emergency.

### Follow-up: Warrior next-swing confirmation

Heroic Strike and Cleave stock ranks share one lane-wide next-main-hand queue
guard. This does not add Cleave or expand area damage selection. A validated
request queued to the proxy, a transport acceptance, and a cast start are
not execution. A same-rank, same-player server spell-go is the observed
execution signal, without proof of the actual target, a hit, or damage.
Exact transport rejection and a matched cast failure are distinct outcomes.

While confirmation is pending or missing, the ordinary selector still
tries other legal spells and basic attacks. A timeout is not evidence
that the server queue is free. An observed combat exit, caster death,
world change, or control handoff clears the guard. Tests cover false
confirmations, normal attack fallback, and resuming after matched
execution; no live behavior was verified.

Inspect `combat explain --json` for `next_swing.pending` and
`next_swing.last_result`. Older retained snapshots leave this field null.

### Follow-up: shared tank mitigation

Protection Warrior Shield Wall and Protection Paladin Divine Protection
share the assigned-tank, critical-health, current nearby PvE attacker,
and self-cast readiness checks. Shield Wall requires observed Defensive
Stance and an equipped shield; Divine Protection retains its Paladin aura
exclusions. Urgent healing and interrupts retain precedence. This does not
authorize Charge, Intercept, Warbringer, or automatic stance changes.

### Follow-up: Frost Ice Barrier

Frost Mage Ice Barrier shares the direct PvE pressure, observed aura
snapshot, and cast-readiness gates used by tank mitigation. At 50%
health or lower, a Frost Mage can use the highest trained rank on
itself when a nearby NPC is directly engaged with it. An observed Ice
Barrier of any rank, Mana Shield, or Ice Block suppresses the choice.
Tank cooldowns retain their own roles and health thresholds. This
does not change Evocation, channel cancellation or Ice Block casting.

### Follow-up: Glyph of Disease

A Death Knight with the stock Glyph of Disease observed on the active
talent tab can use Pestilence to refresh a primary target's two owned,
live diseases when both are soon due. A second target is not required
for this narrow case, but the same conservative area scan remains
mandatory. Unknown ownership, duration, or glyph information doesn't
enable the refresh. A queued request doesn't update either aura; another
attempt waits until both authoritative projected expiry times advance
materially. Ordinary disease applications remain the fallback.

### Follow-up: Hunter aspect maintenance

The existing Hawk/Dragonhawk family fills a confirmed empty aspect slot
only for a stationary, out-of-combat Hunter with a known ranged weapon
and sufficient mana. All observed stock aspects are preserved, even if
a different or higher rank is learned. The same gate is rechecked
before dispatch, so a newly observed aspect isn't overwritten. There
is no automatic active-aspect switching or mobility change.

### Follow-up: Discipline and Restoration healing

Discipline sheltering now distinguishes an emergency ally under a confirmed
direct PvE threat from routine tank prevention. Candidate selection still
requires the same readiness, full aura observation, safe geometry, and
retry rules. Legal self-heals and critical direct heals take precedence.

Restoration can refresh its own timed, near-expiry Rejuvenation on an
assigned tank under observed PvE pressure, without preempting urgent
casts. It does not infer forms or seed missing auras. Priest, Druid, and
tank mitigation use the same tank-role name recognition.
