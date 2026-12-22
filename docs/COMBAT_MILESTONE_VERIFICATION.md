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
