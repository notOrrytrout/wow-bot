# Runtime behavior settings

The supervisor reads `config.toml`. The `runtime_tuning` section controls bounded movement, maintenance, and group behavior.

## First account

Use [config.example.toml](../config.example.toml) and [bots.example.toml](../bots.example.toml) together. Rename the copies to config.toml and bots.toml. The supervisor resolves the roster and relative data paths from the config file's directory. Set data_dir to the directory that contains the four runtime asset folders. Check the upstream realm name and addresses.

Replace CHANGE_ME and Example with the dedicated account name and existing character. The first account in this example uses lane 1. The bot ID is first. Keep the matching account references. Set WOW_TEST_PASSWORD in the supervisor environment. In Bash, use the following commands before startup.

```bash
read -r -s -p 'Test account password: ' WOW_TEST_PASSWORD
echo
export WOW_TEST_PASSWORD
```

Run `unset WOW_TEST_PASSWORD` after the supervisor exits. For PowerShell see [Windows setup](WINDOWS.md). Keep local configuration, passwords, logs and game data out of Git. The example files contain no credentials.

The default runtime asset inventory records metadata, not content identity. For an optional offline check of immediate-file byte digests, see [asset integrity](ASSET_INTEGRITY.md). It does not add content hashing to normal startup.

## Character development

Automatic talent spending defaults to off. For a test character that should
use reviewed builds, set:

```toml
[runtime_tuning.character_development]
auto_talents = false
# specialization_tree = 0
```

Set `auto_talents = true` to opt in. The optional specialization is a class-local
tree index 0, 1 or 2, not a spell ID. The engine uses only reviewed builds and
fresh authoritative point, active-group and character evidence, and only
spends a legal next point through the existing idle and ownership checks.
This does not request a respec or seed an empty dual-spec group. An allocated
build with incompatible or ambiguous evidence does not authorize another
point. Inspect `wowctl talents status`, `talents build` and `talents next`
before enabling spending. See [talent diagnostics](COMBAT_MILESTONE_MATRIX.md#retained-diagnostics).

### Intended specialization and automatic first assignment

The intended specialization is separate from the server-observed active
talent tree. For an empty, currently known single active group, an explicit
configured tree has precedence. Without it, a saved assignment is reused.
If the character has no saved choice, is authoritatively level 1–9, has no
invested talents and the server reports zero free points, the fully observed
worn-item data must be available before the worker can make a first assignment.
A strong existing gear inference can supply intent instead. Otherwise a stable
server/character/class identity hash selects each of the three trees with
equal probability. The worker saves the choice before using it; a restart
does not reroll it. Characters first observed at level 10 or above are not
randomly assigned.

The supervisor configures the separate private preference store under the
writable runtime root's `state/development/` directory. The versioned record
uses the server namespace digest (realm and configured upstream endpoints),
authoritative character GUID and class, not the lane or account name.
It contains no password. The worker loads and saves through a bounded
off-lane task and uses atomic private file publication. Unknown or corrupt
records do not count as absent. No game database write is required for this
preference. Keep the directory private and out of Git.

Actual talent points take priority over intended equipment preference.
For otherwise empty or tied valid talent evidence, the gear policy only
infers a tree from complete observed equipped-item metadata, at least two
independently discriminating worn items and no conflicting informative item.
A valid tie may guide gear only within the leading trees; it cannot authorize
automatic talent spending. Generic item quality, level and armor do not vote
in this inference. Unknown/ambiguous evidence is not a random choice.
A saved preference can guide gear even when `auto_talents` is off.

The intent only influences eligible gear selection and reviewed point
planning. It does not set the authoritative specialization field, grant class
skills, change combat/group policy or authorize actions. Existing active-group,
manual-input, reset and point confirmation checks remain in force; the
current-scope observed-reset and empty-dual-tab guards prevent automatic
seeding. The stored preference alone cannot distinguish an empty single-group
reset that occurred across sessions from a saved assignment with no spent
points. Do not use it as a persistent reset detector. Inferred gear diagnostics
can lag the next scheduler poll. This is not an automated respec command.

### Gear ranking profiles

There is no separate runtime stat-weight configuration. Eligible equipment
comparisons select the built-in class/tree profile from observed talent
evidence first, then compatible intent, with a generic class fallback. The
[30 reference profiles and scoring limitations](PROJECT_DETAILS.md#specialization-specific-gear-weights)
include level-aware floors and verified permanent school-damage equipment
auras; they do not change class eligibility, spend permissions, talent
authority or the specialization assignment rules above.

## Group loot

The bot votes only during a Party or Raid mission. It needs a fresh server roll request, a supported Group Loot or Need Before Greed method, and a choice that the server allows. By default, it passes each roll once.

Use these optional settings to enable non-pass choices:

```toml
[runtime_tuning.group.loot]
need_usable_upgrades = false
greed_non_upgrades = false
disenchant_non_upgrades = false
max_need_quality = 4
```

`need_usable_upgrades` enables Need only when the item is usable, its metadata is known, and authoritative equipment data proves that it improves an equipped slot. `greed_non_upgrades` and `disenchant_non_upgrades` require known metadata and proof that the item is not an upgrade. If the bot does not have enough item or equipment data, it uses Pass when the server allows it. The bot does not vote when the server does not allow Pass and no configured choice is safe.

`max_need_quality` sets the highest item quality for automatic Need votes. The runtime limits this value to 7, the highest WotLK item quality.

Group loot voting is independent of direct loot collection. Existing ownership and lootability checks still control corpse and object loot actions.
