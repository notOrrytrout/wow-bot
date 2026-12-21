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
