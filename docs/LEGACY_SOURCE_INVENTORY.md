# Legacy source inventory

Baseline: `49c2dc231059f8f743d87a02d62c9fede908f8b4`. Local `main` was clean and 31 commits ahead of `origin/main`.
The unchanged proxy tree at baseline is `50b91bb211e59de04682513750f50b4d8314cf47`.

## Git sources

Paths beginning with `WoWDev/` are relative to the mounted WoW development directory. Blank ancestry means the inspected histories do not establish a common commit. Counts use the listed common ancestor, not an assumption of patch uniqueness.

| Source | HEAD | Common ancestry with main | Commits since common ancestor | Staged | Unstaged |
|---|---|---|---:|---|---|
| `WoWDev/wow-bot` | `49c2dc23` | 49c2dc23 | 0 | None | None |
| `WoWDev/Wow_dev_work/refs/ref-wow-bot-old` | `d01d0de8` | Not established | — | None | None |
| `~/Documents/wowdev/wow-bot` | `3f1c6bc1` | aeac7e94 | 29 | None | 21 files changed, 813 insertions(+), 38 deletions(-) |
| `~/Documents/wow-bot-backup-20260926` | `e970ee40` | 38047544 | 1 | None | None |
| `~/Documents/wowdev/wow-bot-chat-clear-forget` | `133eab79` | 5667029f | 2 | None | None |
| `~/Documents/wowdev/refs/ref-wow-bot-old` | `d01d0de8` | Not established | — | None | 3 files changed, 77 insertions(+), 2 deletions(-) |
| `WoWDev/WowRustZips/githistory` | `5afb3a2a` | Not established | — | None | 393 files changed, 211632 deletions(-) |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot` | `d624f01b` | Not established | — | None | None |
| `WoWDev/Wow_dev_work/refs/rusty-bot-wotlk` | `1154d44c` | Not established | — | None | None |

### Development generations

- The mounted legacy reference and Documents legacy reference have the same committed revision, `d01d0de`. The Documents legacy copy also has three modified tracked files; this does not make its worktree byte-identical to the mounted reference.
- The additional Documents checkout is a protected recovery source: 21 tracked edits, **813 insertions and 38 deletions**, plus five untracked files under `openspec/changes/complete-legacy-recovery-crafting-travel/`. It supplies observed trainer, cross-map service, crafting, and player-posture tests; its new proxy dispatch is not eligible for integration.
- The September backup shares `38047544` with main. Its `e970ee40` mixes quest automation and proxy work; compare at behavior/test level, not by cherry-picking the aggregate commit.
- The chat/memory checkout shares `5667029f`; `133eab79` adds proxy commands/config and persistent forget behavior, while main already has persistent-store and clear paths. Do not port the proxy changes.
- The archived `githistory` checkout has many working-tree deletions. Use immutable Git objects: `d4094a4` (death persistence), `bfd6922` (bounded caster posture), `6e3cf06` (group recovery), `1b368a4` (follow and spacing), `7bb419f` (anchors), `37c418e` and `46a4f13` (diagnostics), and `e6a5d90` (supervisor/memory).
- The separate archived Tentacli-era checkout and Rust reference provide comparison sources, not replacements for the current transport.

### Historical agent branches on main

All ten branches remain registered as pre-existing linked worktrees. Their missing/prunable directories are not task-owned and were not pruned. The comparison boundary is `35a1340`. Patch equivalence is not inferred from subjects.

| Branch | Source revision | Main result |
|---|---|---|
| gather_fishing_grind | `6a28f3a` | `05e077c` and `1a10a02` preserve trusted gathering hints but intentionally remove synthetic roaming |
| battleground_goal | `26f961b` | `ff6744b` retains grounded goal/BG gates; patch differs |
| group_follow | `dc8bb6b` | Current routed follower mechanisms and regression remain; see matrix 40 |
| combat_dispel_cc | `96b8122` | Patch equivalent: `eefe0eb` |
| threat_class_combat | `d02a85e` | Patch equivalent: `902d42d` |
| pet_care | `0c606b2` | Patch equivalent: `02f7946` |
| profession_crafting | `0159698` | Main counterpart `1ae68f1`, distinct from protected runtime crafting delta |
| navigation_vision | `05dd2ce` | Patch equivalent: `2ea747a` |
| death_recovery | `0026e67` | `3ffc2ea` differs; current retained the four death fixtures |
| social_replies | `4691506` | Policy remains; runtime chat dispatch is not established |

### Protected Documents source changes

Staged: none. Unstaged tracked source:

- `config.example.json`
- `crates/wow-domain/src/actions.rs`
- `crates/wow-domain/src/controller.rs`
- `crates/wow-engine/src/action/validation.rs`
- `crates/wow-engine/src/lane/engine.rs`
- `crates/wow-infra/src/config/runtime_data.rs`
- `crates/wow-infra/src/world_knowledge/azerothcore.rs`
- `crates/wow-navigation/src/transports.rs`
- `crates/wow-policy/src/gathering/crafting.rs`
- `crates/wow-policy/src/gathering/professions.rs`
- `crates/wow-policy/src/travel.rs`
- `crates/wow-proxy/src/runtime/gameplay.rs`
- `crates/wow-state/src/authoritative.rs`
- `crates/wow-state/src/observation.rs`
- `crates/wow-state/src/reducer.rs`
- `crates/wow-tentacli-adapter/src/runtime.rs`
- `docs/CONFIGURATION.md`
- `docs/TRACEABILITY.md`
- `openspec/changes/integrate-legacy-player-recovery/tasks.md`
- `openspec/changes/integrate-legacy-profession-bootstrap/tasks.md`
- `tools/tests/test_wow_bot_service.py`

In-scope untracked paths:

- `openspec/changes/complete-legacy-recovery-crafting-travel/design.md`
- `openspec/changes/complete-legacy-recovery-crafting-travel/proposal.md`
- `openspec/changes/complete-legacy-recovery-crafting-travel/specs/buff-maintenance/spec.md`
- `openspec/changes/complete-legacy-recovery-crafting-travel/specs/gathering-professions/spec.md`
- `openspec/changes/complete-legacy-recovery-crafting-travel/tasks.md`

## Recorded non-temporary Git refs and worktrees

### `WoWDev/wow-bot`

Branch tips: `agent/battleground_goal 26f961b`, `agent/combat_dispel_cc 96b8122`, `agent/death_recovery 0026e67`, `agent/gather_fishing_grind 6a28f3a`, `agent/group_follow dc8bb6b`, `agent/navigation_vision 05dd2ce`, `agent/pet_care 0c606b2`, `agent/profession_crafting 0159698`, `agent/social_replies 4691506`, `agent/threat_class_combat d02a85e`, `main 49c2dc2`.

- `WoWDev/wow-bot` (49c2dc231059f8f743d87a02d62c9fede908f8b4, branch main)
- `~/Documents/wowdev/wow-bot-agent-1` (6a28f3a42ebf1cf952bfd2f8432e61c0dfb58214, branch agent/gather_fishing_grind, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-10` (4691506975d35629d4bccd62e45d3544475686b2, branch agent/social_replies, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-2` (26f961b7c19f10fbc90d69ecc07556b756ee60ac, branch agent/battleground_goal, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-3` (dc8bb6bb811a2b35e738716286151e2b355de8c5, branch agent/group_follow, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-4` (96b8122fabf45ac8c49d3d78017678332868c6e6, branch agent/combat_dispel_cc, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-5` (d02a85eb712dd7b2d38d07dd947301d8f0b3b967, branch agent/threat_class_combat, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-6` (0c606b2b7d7c0eb901e3d5711ab4b551aa2962a3, branch agent/pet_care, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-7` (01596983f80b0302651c9cf80aaebe49bafda446, branch agent/profession_crafting, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-8` (05dd2ce13d2a5411b156404c0b5d4f217f625755, branch agent/navigation_vision, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-9` (0026e676ce7140616cc76c18d8848d12946d6bb9, branch agent/death_recovery, pre-existing prunable registration)

### `WoWDev/Wow_dev_work/refs/ref-wow-bot-old`

Branch tips: `review-fixes-comprehensive d01d0de`.

- `WoWDev/Wow_dev_work/refs/ref-wow-bot-old` (d01d0de8145f5273688bc1797fa6012b2370e932, branch review-fixes-comprehensive)

### `~/Documents/wowdev/wow-bot`

Branch tips: `agent/bank-deposits cf1ab60`, `agent/battleground_goal 26f961b`, `agent/chat-clear-forget 133eab7`, `agent/class-trainer-travel 64d1724`, `agent/combat-potions 2ef780b`, `agent/combat_dispel_cc 96b8122`, `agent/death_recovery 0026e67`, `agent/emergency-consumables 0e655cd`, `agent/gather_fishing_grind 6a28f3a`, `agent/grind-selection-safety 47c4d90`, `agent/group_follow dc8bb6b`, `agent/navigation_vision 05dd2ce`, `agent/pet_care 0c606b2`, `agent/profession_crafting 0159698`, `agent/ranged-ammo 6fd11dc`, `agent/reagent-restock b0749bc`, `agent/safe-mail-collection 42c9658`, `agent/social_replies 4691506`, `agent/threat_class_combat d02a85e`, `agent/travel-form-cleanup e4df03e`, `agent/vendor-offers 92b4a2c`, `agent/vendor-recovery-supplies 8ba64f4`, `main 3f1c6bc`.

- `~/Documents/wowdev/wow-bot` (3f1c6bc14363dcabf2fb2419234fdb88d5117721, branch main)
- `~/Documents/wowdev/wow-bot-agent-1` (6a28f3a42ebf1cf952bfd2f8432e61c0dfb58214, branch agent/gather_fishing_grind, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-10` (4691506975d35629d4bccd62e45d3544475686b2, branch agent/social_replies, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-2` (26f961b7c19f10fbc90d69ecc07556b756ee60ac, branch agent/battleground_goal, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-3` (dc8bb6bb811a2b35e738716286151e2b355de8c5, branch agent/group_follow, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-4` (96b8122fabf45ac8c49d3d78017678332868c6e6, branch agent/combat_dispel_cc, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-5` (d02a85eb712dd7b2d38d07dd947301d8f0b3b967, branch agent/threat_class_combat, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-6` (0c606b2b7d7c0eb901e3d5711ab4b551aa2962a3, branch agent/pet_care, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-7` (01596983f80b0302651c9cf80aaebe49bafda446, branch agent/profession_crafting, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-8` (05dd2ce13d2a5411b156404c0b5d4f217f625755, branch agent/navigation_vision, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-9` (0026e676ce7140616cc76c18d8848d12946d6bb9, branch agent/death_recovery, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-chat-clear-forget` (133eab79e02e72a89de8fd9fe2e67aab73a40d1a, branch agent/chat-clear-forget)

### `~/Documents/wow-bot-backup-20260926`

Branch tips: `agent/battleground_goal 26f961b`, `agent/combat_dispel_cc 96b8122`, `agent/death_recovery 0026e67`, `agent/gather_fishing_grind 6a28f3a`, `agent/group_follow dc8bb6b`, `agent/navigation_vision 05dd2ce`, `agent/pet_care 0c606b2`, `agent/profession_crafting 0159698`, `agent/social_replies 4691506`, `agent/threat_class_combat d02a85e`, `main e970ee4`.

- `~/Documents/wow-bot-backup-20260926` (e970ee408a913a15e567d1e6d16246c01a1b1afa, branch main)
- `~/Documents/wowdev/wow-bot-agent-1` (6a28f3a42ebf1cf952bfd2f8432e61c0dfb58214, branch agent/gather_fishing_grind, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-10` (4691506975d35629d4bccd62e45d3544475686b2, branch agent/social_replies, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-2` (26f961b7c19f10fbc90d69ecc07556b756ee60ac, branch agent/battleground_goal, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-3` (dc8bb6bb811a2b35e738716286151e2b355de8c5, branch agent/group_follow, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-4` (96b8122fabf45ac8c49d3d78017678332868c6e6, branch agent/combat_dispel_cc, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-5` (d02a85eb712dd7b2d38d07dd947301d8f0b3b967, branch agent/threat_class_combat, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-6` (0c606b2b7d7c0eb901e3d5711ab4b551aa2962a3, branch agent/pet_care, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-7` (01596983f80b0302651c9cf80aaebe49bafda446, branch agent/profession_crafting, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-8` (05dd2ce13d2a5411b156404c0b5d4f217f625755, branch agent/navigation_vision, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-9` (0026e676ce7140616cc76c18d8848d12946d6bb9, branch agent/death_recovery, pre-existing prunable registration)

### `~/Documents/wowdev/wow-bot-chat-clear-forget`

Branch tips: `agent/bank-deposits cf1ab60`, `agent/battleground_goal 26f961b`, `agent/chat-clear-forget 133eab7`, `agent/class-trainer-travel 64d1724`, `agent/combat-potions 2ef780b`, `agent/combat_dispel_cc 96b8122`, `agent/death_recovery 0026e67`, `agent/emergency-consumables 0e655cd`, `agent/gather_fishing_grind 6a28f3a`, `agent/grind-selection-safety 47c4d90`, `agent/group_follow dc8bb6b`, `agent/navigation_vision 05dd2ce`, `agent/pet_care 0c606b2`, `agent/profession_crafting 0159698`, `agent/ranged-ammo 6fd11dc`, `agent/reagent-restock b0749bc`, `agent/safe-mail-collection 42c9658`, `agent/social_replies 4691506`, `agent/threat_class_combat d02a85e`, `agent/travel-form-cleanup e4df03e`, `agent/vendor-offers 92b4a2c`, `agent/vendor-recovery-supplies 8ba64f4`, `main 3f1c6bc`.

- `~/Documents/wowdev/wow-bot` (3f1c6bc14363dcabf2fb2419234fdb88d5117721, branch main)
- `~/Documents/wowdev/wow-bot-agent-1` (6a28f3a42ebf1cf952bfd2f8432e61c0dfb58214, branch agent/gather_fishing_grind, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-10` (4691506975d35629d4bccd62e45d3544475686b2, branch agent/social_replies, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-2` (26f961b7c19f10fbc90d69ecc07556b756ee60ac, branch agent/battleground_goal, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-3` (dc8bb6bb811a2b35e738716286151e2b355de8c5, branch agent/group_follow, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-4` (96b8122fabf45ac8c49d3d78017678332868c6e6, branch agent/combat_dispel_cc, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-5` (d02a85eb712dd7b2d38d07dd947301d8f0b3b967, branch agent/threat_class_combat, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-6` (0c606b2b7d7c0eb901e3d5711ab4b551aa2962a3, branch agent/pet_care, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-7` (01596983f80b0302651c9cf80aaebe49bafda446, branch agent/profession_crafting, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-8` (05dd2ce13d2a5411b156404c0b5d4f217f625755, branch agent/navigation_vision, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-agent-9` (0026e676ce7140616cc76c18d8848d12946d6bb9, branch agent/death_recovery, pre-existing prunable registration)
- `~/Documents/wowdev/wow-bot-chat-clear-forget` (133eab79e02e72a89de8fd9fe2e67aab73a40d1a, branch agent/chat-clear-forget)

### `~/Documents/wowdev/refs/ref-wow-bot-old`

Branch tips: `review-fixes-comprehensive d01d0de`.

- `~/Documents/wowdev/refs/ref-wow-bot-old` (d01d0de8145f5273688bc1797fa6012b2370e932, branch review-fixes-comprehensive)

### `WoWDev/WowRustZips/githistory`

Branch tips: `main 5afb3a2`.

- `WoWDev/WowRustZips/githistory` (5afb3a2a91a4afaa1ae486ef5036ce067b37b1b5, branch main)

### `WoWDev/WowRustZips/bkup/tentacli-llm-bot`

Branch tips: `main d624f01`.

- `WoWDev/WowRustZips/bkup/tentacli-llm-bot` (d624f01b9c7a602588ee6e9d63a4bff9900c424a, branch main)

### `WoWDev/Wow_dev_work/refs/rusty-bot-wotlk`

Branch tips: `main 1154d44`.

- `WoWDev/Wow_dev_work/refs/rusty-bot-wotlk` (1154d44c1ecf422a7e0a4a1bb5d723183692c916, branch main)

## Earlier snapshots

Indexed source member metadata for the project archives below, without extracting or running their contents. Index hashes fingerprint member names/size/CRC (name/size for TAR), not every source blob. Selected source blobs from the focused caster/movement archives and quarantined September snapshot match archived Git variants. The separately named old-bot-with-all-capibilites ZIP matched the `d01d0de` quest, group, PvP, goal, raid, memory, inference and API files checked by the helpers. A metadata index alone does not establish full behavioral equivalence.

| Archive | Source members | Test/fixture-named members | Index SHA-256 (prefix) |
|---|---:|---:|---|
| `~/Documents/wowdev/wow-bot.zip` | 317 | 4 | `2f70bf72acb699d2` |
| `WoWDev/Quarantine/20261214T060434Z/WowRustZips/Latest-wow-bot17-9.zip` | 318 | 22 | `5b7647dddef5c08e` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot fix.zip` | 134 | 4 | `d713a99b02d684c7` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-00011.zip` | 87 | 2 | `e63e290ef31068ae` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-0004.zip` | 92 | 2 | `19f8a785b36b025d` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-0005-1.zip` | 92 | 2 | `bff8602d506c3d61` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-0005.zip` | 92 | 2 | `3146da5394e47d01` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-0008.zip` | 93 | 2 | `2656da30d336979b` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-8-29-2-compiles.zip` | 190 | 9 | `e62b969be3dc01cb` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-8-29-2-fixed-module-splits-compile-fix.zip` | 222 | 10 | `ceb509209ab7124d` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-8-29-2-fixed-module-splits.zip` | 222 | 10 | `50832c62d2d31b5d` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-8-29-2.zip` | 190 | 9 | `38bb4ee3701ba77b` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-async-combat-travel-merged-compiles-2026-08-28.zip` | 165 | 8 | `d580e93800768404` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-backup-compiles-20260828.zip` | 167 | 8 | `c998bbbfa8af980d` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-best-merged.zip` | 144 | 7 | `7e9b0ff52592ba8b` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-best-runtime-fixes-0013.8.zip` | 144 | 7 | `695cb9f6e42be01b` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-cleaned-legacy-removed-compiles-2026-08-28.zip` | 165 | 8 | `b487b62da366697d` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-compiles-clippy.zip` | 168 | 8 | `8d74f78fc5bf18d3` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-fix.zip` | 134 | 4 | `8c061043aaea79a2` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-fixed-backup-2026-08-29.zip` | 168 | 8 | `206195e344581649` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-fixed-three-issues-compiles-source-backup-2026-08-28.zip` | 165 | 8 | `23590bf7f743b5d4` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-loot-recipient-travel-generation.zip` | 168 | 8 | `166352528239eca2` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-loot-task-death-recovery.zip` | 168 | 8 | `fa9df09086509657` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-multi-bot-roster-pet-fixes.zip` | 225 | 10 | `83bab817432f2f15` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-old.zip` | 125 | 4 | `a22f70ee9f19fd77` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-pre-git-20260829-234709.tar.gz` | 446 | 20 | `d962dbe8a99aa38f` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-review-1-fixed-no-build-artifacts.zip` | 227 | 11 | `da4eccef32b2a8c2` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-review-2-fixed-no-build-artifacts.zip` | 227 | 11 | `3c97e99d240d2bad` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-review-audit-offensive-hardening-fixed-no-build-artifacts.zip` | 228 | 11 | `8e70422d7ccebde9` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-source-backup-20260828.zip` | 166 | 8 | `6830106befb45f7f` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-travel-preparation-taskruntime-fixed-compiles-2026-08-28.zip` | 165 | 8 | `7f27b720f4641de2` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-updated.zip` | 167 | 8 | `b0c2198b7f0b7c92` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-working-backup-2026-08-29-0911.zip` | 172 | 8 | `7e01a4f15e4001af` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot-wotlk-time-sync-item-query-fix-six-fixes.zip` | 225 | 10 | `180dddba4b93b8b8` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot.zip` | 167 | 8 | `b0c2198b7f0b7c92` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot1.zip` | 89 | 2 | `c179b05db47738dc` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot8-29.zip` | 176 | 8 | `c616f58fe57bdc51` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot_checkpoint_pre-quest-loot-fixes_2026-08-27.zip` | 161 | 8 | `a25834217bc658c4` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot_checkpoint_quest-loot-fixes_2026-08-27.zip` | 161 | 8 | `1da1c089ee09de51` |
| `WoWDev/WowRustZips/bkup/tentacli-llm-bot_runtime-diagnostics-and-questing-fixes_2026-08-27.zip` | 161 | 8 | `6738b918f1a55cde` |
| `WoWDev/WowRustZips/tentacli-llm-bot 9-6-26.zip` | 258 | 13 | `0c82a2f3c3f25e9f` |
| `WoWDev/WowRustZips/tentacli-llm-bot-1222.zip` | 254 | 13 | `d58cff4d05bb3d4f` |
| `WoWDev/WowRustZips/tentacli-llm-bot-before-proxy-changes.zip` | 242 | 12 | `86e46748ceb9468f` |
| `WoWDev/WowRustZips/tentacli-llm-bot-clean-20260830-175604.zip` | 225 | 10 | `bc2c8f3f0b7e7f75` |
| `WoWDev/WowRustZips/tentacli-llm-bot-repairs-2026-09-06.zip` | 258 | 13 | `e293e0312e3dfd54` |
| `WoWDev/WowRustZips/wow-bot-104.zip` | 402 | 17 | `c61273a8455081c1` |
| `WoWDev/WowRustZips/wow-bot-bounded-solo-caster-posture.zip` | 402 | 17 | `19f524cf661300fd` |
| `WoWDev/WowRustZips/wow-bot-movement-ownership-fix.zip` | 402 | 17 | `542f0d68350af32c` |
| `WoWDev/WowRustZips/wow-botupdated1152.zip` | 402 | 17 | `91e46ef7f10af28a` |
| `WoWDev/Wow_dev_work-2/tentacli-llm-bot-8-26-12am.zip` | 133 | 4 | `54fa3aee1721d9ab` |
| `WoWDev/Wow_dev_work-2/tentacli-llm-bot-player-behavior-compile-test-0013.7-clean.zip` | 119 | 119 | `35c80ca4dcac986c` |
| `WoWDev/Wow_dev_work-2/tentacli-llm-bot-player-behavior-compile-test-0013.7-fixed.zip` | 119 | 119 | `a50e6df079d507c7` |
| `WoWDev/Wow_dev_work-2/tentacli-llm-bot.zip` | 119 | 4 | `c143e0bb8016edf4` |

## Comparison and preservation boundaries

Inspect only project source, test fixtures and Git metadata. Saved account configuration, private runtime logs, and server protections are out of scope. Do not use archives as executable inputs. Temporary worktrees are based on the same clean revision, not the protected development checkouts.
The workspace guidance names an older working path that is not present. The user-supplied plan identifies the mounted checkout and exact revision, and both were verified before creating isolated worktrees.
The historical comparison found clear patch equivalents, selectable source evidence, and separate compatibility boundaries; not every archive member received a semantic comparison.

## Follow-up source and plan cross-check

The [follow-up content comparison](LEGACY_SOURCE_COMPARISON.json) records audited source-member counts and reference matches for 54 project archives; see the [plan audit](LEGACY_RESTORATION_PLAN_AUDIT.md) for limits and findings.
