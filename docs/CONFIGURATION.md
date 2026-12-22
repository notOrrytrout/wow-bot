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
