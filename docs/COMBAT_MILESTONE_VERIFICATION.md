# Character development and combat integration verification

Baseline: local main `23739dc`, clean, six commits ahead of the tracked
`origin/main`. No changes were pushed. The three isolated task worktrees
started from the same revision. Existing checkouts, configuration, and
running sessions were left in place.

## Integration register

| Scope | Accepted changes on local main |
| --- | --- |
| Input ownership and NPC range | `1da81a5`, `40cbe50` |
| Confirmed empty quest replies and discovery | `487dee4` |
| Atlas: talent planning, stock metadata, reported points and provenance | `0d8fdc8`, `b88dac4`, `a6ffd2e`, `9b5c0b5` |
| Atlas and integration: typed authorization and opt-in confirmation | `0a873b5`, `8844288` |
| Scout: Warrior Execute, Warlock Death Coil, Hunter melee and Rogue finishers, Paladin Hammer of Wrath | `2da402e`, `ed15a30`, `c1b9438` |
| Scout and integration: retained choice and confirmed cast evidence | `ca41254`, `c7411c0` |
| Sage and Atlas: CLI views, quest/combat-safe preview, training and history | `28b5f6b`, `b662bd4`, `3e4e9aa`, `539af0f`, `7699e7d`, `8a704eb` |

## Verification

- On Apple Silicon macOS, the combined offline package run passed 927 tests;
  four pre-existing ignored tests did not run. Included worker policy/engine,
  proxy library, observation adapter, state, configuration, generator, and
  CLI tests, including synthetic private-socket fixtures.
- `cargo check --locked --offline --workspace --all-targets` passed on
  macOS. This does not establish runtime success on another platform.
- The macOS release `wowctl` was built. A one-second synthetic idle capture
  kept all five supplied events with equal normalized output and quality.
  One run is a correctness smoke check, not evidence of a speedup.
- No live talent purchases, realm tests, supervisor or worker release builds,
  deployment, or server restarts were performed.

Review [the matrix](COMBAT_MILESTONE_MATRIX.md) before treating any older
behavior as restored. Twenty-eight of 30 historical talent builds passed
complete 71-point offline simulation. Retribution and Death Knight Frost
remain quarantined, and automatic talent spending is off by default.
Unverified behavior was not filled in from guessed client state.

## Talent follow-up: 30/30 stock builds

The original 28/30 result above describes the first milestone. The two
remaining builds now complete without changing their intended 71 ranks.
The original client and server build-12340 talent rows were compared, and
the generator keeps the two dangling dependency IDs with a stock-data
annotation. Every real rank dependency is still checked. The allocation
fixture gives one reported free point at each simulated level from 10 to
80, validates the order and exact rank confirmation, and checks that the
observed ranks keep the chosen specialization.

Offline lane fixtures also verify both arrival orders for the level-10
unit update and talent snapshot, manual-spend replanning, and active-tab
switches. A manual client talent request yields control and makes the
old balance unusable until the server sends a fresh snapshot. An active
tab change cancels pending work and waits for a newer active-tab snapshot.
An empty dual-spec tab or an already observed build that was reset is
not silently seeded from the fresh-character preference.

### Separate private-realm acceptance (not run)

Use a dedicated account and disposable characters on an explicitly
approved private realm in real-client mode. Leave shared accounts and
normal configuration untouched. Automatic spending remains off by
default; opt in only for the test character configuration.

1. **Level-up:** begin with a level-9 character and no free points. After
   a real level to 10, verify one typed rank request and a newer server
   observation showing exactly that rank and one fewer free point. Leave
   the character idle for another cycle and check there is no repeat.
2. **Manual spend:** with points available, spend a point manually.
   Verify the handoff and absence of a stale automated request. Once
   the server reports new ranks and balance, a compatible reviewed build
   may resume. An incompatible spend must report a conflict and do nothing.
3. **Specialization:** switch to another seeded tab on a disposable
   dual-spec character. Verify that old work is cancelled and inactive
   ranks cannot confirm it. No point may be sent on the first switching
   snapshot; wait for a fresh authoritative active-tab observation before
   checking the new state's legal next point. An empty tab must stay idle.

Use the retained `talents explain --json` and `talents history --json`
views on the selected lane to distinguish a queued point from a confirmed
rank. Retain only sanitized state and results, not credentials or raw logs.

## Roadmap follow-up: scoped offline coverage

Baseline: local main `b26ecb9`. This follow-up changes the selector,
equipment policy and validation, trainer policy, pet recall policy and
development inventory. It does not change network or game client code.

- Protection Paladin: prefer Divine Protection for an assigned,
  low-health tank with observed PvE pressure and legal aura/readiness
  evidence. An urgent heal or interrupt still takes precedence.
- Pet retreat: require observed same-floor attacker geometry and veto
  recall when a hostile player targeting the owner or pet may be present.
- Equipment: compare legal off-hand upgrades and combined hand value.
  Require observed Dual Wield and ordinary proficiency, discount only
  off-hand damage, and preserve a tank specialization's shield from
  automatic off-hand weapon replacements. This does not infer Titan's
  Grip or perform coordinated two-item swaps.
- Training: an observed trainer list permits an offer preview, but an
  automatic purchase still needs an authoritative balance that covers
  the price plus the normal cash reserve. A stale balance or suspect
  snapshot is not purchase authority.
- Development coverage: `wowctl development coverage --json` and its
  `missing`, `classes`, and `regressions` views report checked-in
  evidence, not current runtime or realm observations.

### Follow-up verification results

- Apple Silicon host: 667 tests passed across `wow-policy`, `wow-engine`
  and `wowctl`; three existing tests were ignored. Five additional CLI
  integration fixtures failed to bind their synthetic Unix sockets under
  the sandbox on both the unchanged baseline and the patched checkout.
  A targeted run excluding those five passed.
- The strengthened combat harness exercises one learned rank and one
  unlearned case per specialization, with both Feral power profiles:
  31 fixtures for 30 specializations. This is representative rotation
  coverage, not complete class behavior. All 30 talent builds still
  complete their separate 71-point simulations.
- `cargo check --locked --offline -p wowctl -p wow-policy -p wow-engine
  --target x86_64-pc-windows-gnu --all-targets` passed as a Windows
  cross-check. No Windows binary was run.
- All four `wowctl development` JSON views ran from the local macOS
  release CLI with no retained state or configured server, and matched
  debug output. This is not a worker or supervisor release-runtime test.

No full workspace or live-realm run was performed.

### Warrior queue follow-up

The offline lane fixture sends a stock Heroic Strike rank, receives a
transport acknowledgment and an unrelated rank result, and still sends
a basic attack instead of requeueing. A matching server cast observation
then permits the next queue. Separate cases cover failure, timeout,
scope reset, unlearned or unrelated spells, and retained CLI evidence.
The historical scoped policy, engine and CLI suite passed 673 tests, with
three existing ignores and the same five sandbox-blocked socket fixtures
excluded. No live cast, hit, or damage was observed in that offline pass.
The later documentation review did not rerun this suite.

The separately reported 64–197 ms interval measured consumption-to-requeue,
not the initial moment the ability became usable. The original timing evidence
was not independently recovered in the later review. Queue submission,
acceptance, execution and a hit or damage remain distinct observations. The
interval does not establish actual client-server parity, first-readiness timing,
or successful execution. The Warrior milestone remains partial.

### Next offline batch: shared gameplay rules

- Warrior Shield Wall reuses the assigned-tank mitigation selector.
  It needs observed Defensive Stance, an equipped shield, critical
  health, and direct nearby PvE pressure. Charge, Intercept and
  Warbringer remain unimplemented by this batch.
- Equipment maintenance, late action validation, and unarmed recovery
  diagnostics share the same confirmed-backpack-copy check. Scoring
  and reward metadata requests share the displaced-hand definition.
- Five automatic vendor policies use the same one-lot stock and copper
  checks; equipment still has its lower budget cap and single-item
  requirement, and trainers keep separate current-balance authority.
- Ordinary cast and Warrior next-swing evidence share caster/rank
  matching and a time window, but only the next-swing guard requires a
  specific requested target for failures. The CLI inventory test now
  checks that evidence paths resolve inside the checkout.
- Hunter Call and Revive Pet use the same observed recovery decision for
  planning and final maintenance validation. The stationary and hostile
  pressure checks are shared with Warlock recovery. No automatic
  Mend Pet or Feed Pet was added.

The combined macOS suite passed 685 scoped tests, with three existing
ignores and five previously sandbox-blocked socket fixtures excluded.
The Windows x64 cross-check passed for policy, engine, and CLI. This did
not run the game client, a realm, or a Windows binary.

### Hunter, Mage, and Death Knight offline batch

- Hunter aspect maintenance uses the existing Hawk/Dragonhawk family and
  checks for an empty aspect slot at selection and final validation.
  Observing a manual aspect before dispatch cancels maintenance.
- Frost Ice Barrier shares direct-pressure checks with tank mitigation.
  Checked same-map distance is reused for that defense, Discipline
  shielding, and Shaman support totems.
- Death Knight Glyph of Disease uses the same active-glyph catalog as
  Mage companion maintenance. Primary refresh retains the Pestilence
  area checks and needs observed timer progress before repeating.
- Automatic recovery food and drink, combat consumables, and mana gems
  share the same confirmed base-backpack identity rules. Selection and
  mana-gem validation use the same slot, GUID, and item-count evidence.

The combined macOS run passed 714 tests across domain, policy, engine
and CLI, with three existing ignores and five previously sandbox-blocked
socket fixtures excluded. Those four packages passed the Windows x64
cross-check. No realm, game client, or Windows executable was run.

### Empty equipment slots

A confirmed empty destination contributes zero to the current loadout
score. A usable owned item can fill that vacancy even if its score is
also zero. The same decision is used for quest rewards and upgrade
classification. A vacancy never stands in for an unknown equipped
item, and a hand swap that displaces an off-hand item remains a
replacement. Vendor upgrades still have to meet their existing score
and budget thresholds. The lane regression checks that the worker
queues an actual equip action for a zero-score ring and doesn't
repeat it once the physical copy is observed equipped.

### Shared observation checks

Group-follow anchors, grind targets, gathering nodes, corpses, fishing
bobbers, and trade proximity use the same finite-distance and same-map
check without changing their separate range limits. Gear selection and
final equip checks reuse the base-backpack identity lookup used for
items such as mana gems. Equipping also requires a confirmed destination
and rejects a copy already observed on the character.

Restoration Druid Rejuvenation only refreshes a known owned, nearly expired
aura on an assigned tank under observed PvE pressure. Discipline emergency
shielding reuses ordinary shielding's aura and retry checks, and does not
preempt a legal urgent direct heal. Optional Warlock stone crafting checks
the stock recovery reserve at selection and final validation. The action
sender fences another optional spend until authoritative counts decrease
or the proxy rejects that exact action. It does not fence demon summons or
use of an existing Soulstone.

The combined scoped offline domain, policy, engine, and CLI run passed
728 tests with three existing ignores. The five previously sandbox-blocked
socket fixtures were excluded. No game client or realm was started.
