# Running wow-bot

## Connect a player for in-game commands

Start the supervisor with `--attended-only` to wait for player login. Check the authentication address printed at startup. Close the game before you change either client file. For a client on the same computer with the default player listener, set the following values.

| Client file | Setting |
| --- | --- |
| `Data/<locale>/realmlist.wtf` | `SET realmlist 127.0.0.1:3725` |
| `WTF/Config.wtf` | `SET realmList "127.0.0.1:3725"` |

For a remote client, use the reachable supervisor host. Use the configured player authentication port. Omitting the port can send the client directly to the game server. Log in again with an enabled roster account and enter the world.

Run `wowctl connection status 1 --json` with your lane number. Wait for `player_in_world`, then try `.bot status` in Say chat. Check the response before selecting a mission, which enables bot control automatically. The supervisor terminal uses a separate command path.

Use `.bot auto` in game or `.bot auto <character>` in the terminal to replace the current mission with the unattended questing default, including chat permission. The mission appears as `Quest`. Mission commands enable control automatically; use `.bot on` after `.bot off` to resume the retained mission. If no mission is selected, `.bot on` leaves the character idle. Manual movement still takes priority.

In attended mode the supervisor reports an error after 30 seconds without a configured player bridge. If a player attached and world entry is still pending after 30 seconds, it prints a warning. Each alert fires once per wait. The supervisor stays available for a retry. A slow login can also trigger the alert. See [connection diagnostics](docs/WOWCTL.md#check-the-player-connection).

## First run

On Windows, follow the [Windows guide](docs/WINDOWS.md). For macOS and Linux, build the three programs together. Run these commands from the repository root. The copy commands preserve existing files.

```sh
cargo build --release --locked -p wow-bot-supervisor -p wow-bot-worker -p wowctl
cp -n config.example.toml ../config.toml
cp -n bots.example.toml ../bots.toml
```

Edit the copies before startup. Follow the [configuration guide](docs/CONFIGURATION.md).

The supervisor reads user settings from `config.toml` and account data from `bots.toml`. Keep both files beside the `wow-bot/` directory. The `bots.roster_file` path in `config.toml` can be relative to that file. Users do not need to edit JSON. On Unix, the supervisor restricts the TOML files to owner access. On Windows, store them in a private user folder.

The supervisor stores its writable files in the repository by default:

```text
<repo>/wow-bot-data/
```

This default is the same on Windows, macOS, and Linux. Set `WOW_BOT_HOME` to use a different bot-owned root.

The bot-owned directory contains `logs/`, `generated/`, `cache/`, and `state/`. Service launch files, copied executables, and console output stay under `wow-bot/tmp/`. AzerothCore's data directory is a separate, read-only input. wow-bot must not write generated files into the AzerothCore directory.

Set these values before the first run:

1. Set `data_dir` in `config.toml` to the AzerothCore runtime-data directory. It must contain non-empty `dbc/`, `maps/`, `vmaps/`, and `mmaps/` directories.
2. Set upstream hosts, ports, and listener addresses in `config.toml`.
3. Add accounts and bots in `bots.toml`. Each enabled bot entry starts one account session. The account password can be a value in `bots.toml` or an environment variable named by `password_env`.

For headless accounts on an AzerothCore server with Warden enabled, set
`proxy.warden_client_image` in `config.toml` to the local WoW
3.3.5a `Wow.exe` path. The headless proxy uses this image to answer memory
checks. It verifies the server's Warden module and answers its check rounds.
An unknown module or check stops the headless session with an error.

## Headless or advanced setup

Provide the AzerothCore data directory directly:

```sh
cargo run -p wow-bot-supervisor -- --data-root /path/to/azerothcore/data
```

Select a config location when needed:

```sh
cargo run -p wow-bot-supervisor -- --config /path/to/config.toml
```

The bot's writable root remains `<repo>/wow-bot-data` even when `--config` points elsewhere, unless `WOW_BOT_HOME` explicitly overrides it.

## Normal startup

```sh
RUST_LOG=info ./target/release/wow-bot-supervisor --config ../config.toml
```

The supervisor binds the worker-control socket, starts one worker process per enabled account, starts player auth/world listeners, starts the transparent-world listener, and clears worker startup gates after routing is ready.

When started in a terminal, the supervisor asks for a replacement if the
explicit `--config` file is missing or points to a directory, or if a
configured AzerothCore data path is invalid. If only one of `dbc`, `maps`,
`vmaps`, or `mmaps` is invalid, it asks for that folder and keeps the other
paths. Interactive TOML corrections apply to this start; update the TOML file
to keep them. A background start reports the invalid path and exits instead
of prompting. An invalid explicit `--data-root` is an error.

Set `RUST_LOG=debug` or `RUST_LOG=trace` for more diagnostics.

Startup no longer rewrites unchanged persistent configuration; explicit
configuration saves use the existing private temporary-file publication path
so an interrupted write does not truncate the previous complete file. Startup
readiness is withdrawn on retired or stale worker transport. The connection
report separates current transport heartbeat from fresh matching engine
evidence; a freshly written status file alone does not establish worker
readiness. See [connection checks](docs/WOWCTL.md#check-the-player-connection).

On an orderly supervisor stop, workers have a bounded graceful-exit interval
before forced fallback. Forced cleanup is reported as failure rather than
as successful graceful shutdown. Keep the game server and database available
until the worker and supervisor have finished stopping.

## Check the first session

Use the same data root for the supervisor and CLI. Replace lane 1 with the numeric lane in your roster. The examples read recorded state and do not send commands.

```sh
./target/release/wowctl equipment status 1 --offline --json
./target/release/wowctl equipment history 1 --offline --json
./target/release/wowctl progress report 1 --offline --json
```

For an empty main hand, compare the selected item with the next observed slot 15. See [equipment diagnostics](docs/WOWCTL.md#equipment-and-unarmed-warrior-recovery) for missing proficiency data. For travel with an empty journal, see [quest hub search](docs/QUEST_AUTONOMY.md#empty-journal-hub-search). Windows users can follow the [PowerShell examples](docs/WINDOWS.md#check-an-empty-weapon-slot).

## macOS background service

Use the repository service script to keep the supervisor running after the terminal closes. The script builds the supervisor and worker when required, writes its launchd plist, binaries, and console log under the ignored `wow-bot/tmp/` directory, and loads the service only when you start it. It does not enable automatic login startup.

```sh
./tools/wow-bot-service.sh start
./tools/wow-bot-service.sh status
./tools/wow-bot-service.sh restart
./tools/wow-bot-service.sh stop
# Select a different existing configuration explicitly.
./tools/wow-bot-service.sh restart --config /path/to/config.toml
```

For start or restart without `--config`, the script selects the existing adjacent `config.toml` first. If that file is absent, it selects the existing `wow-bot-data/config.json`. A supplied path is authoritative: an invalid path does not fall back to a different profile. Check the enabled profiles in the selected configuration or its TOML roster before starting a service.

The script uses the offline Rust `wowctl service-files` helpers to stage matching binaries, validate the selected private configuration, enabled roster and runtime-data paths, and generate the launchd plist. On preflight failure it leaves an existing service and its installed files alone. Preflight does not create settings, change configuration file permissions, check realm readiness, or start or stop services.

The supervisor log remains at `wow-bot-data/logs/wow-bot.log`. Launchd captures stdout and stderr at `wow-bot/tmp/logs/supervisor-console.log`.

## Gameplay debug report

On an authorized private test realm, use the bot's existing `.log start`,
`.log mark`, and `.log stop` commands. The stop command gives the local
Action Log file. To share a metadata-only report without the source capture:

```sh
wowctl debug report --action "$ACTION_LOG" \
  --diagnostic "$MATCHING_LANE_JSONL" > "$REPORT"
```

The optional `--diagnostic` flag may be repeated (one file per stream of
the same lane). The report gives packet counts by direction, opcode and
source, relative timing, diagnostic coverage of the capture window, and
visible sequence gaps. A recorded packet may be an attempted or observed
frame, not confirmation that the server received it. No account names,
marker text, packet bodies, fingerprints, positions, or raw log excerpts
are exported. This tool reads only local files and does not launch WoW,
send packets, or upload anything. Exit code 2 means the output is partial.

## World-knowledge generator

With no output argument, generated knowledge is written under the bot-owned `generated/` directory:

```sh
wowctl generate assets
```

An explicit output path is still supported for development/testing.

## Startup network checks

Before workers are spawned, the supervisor verifies that both configured AzerothCore services accept TCP connections. If `authserver` or `worldserver` is down, startup stops with the failed service name, endpoint, and topology-specific guidance.

When AzerothCore runs on the same machine, upstream auth/world hosts are configured as loopback automatically. If WoW clients on other computers will connect, setup automatically detects this bot machine's reachable IPv4 address and advertises it; manual address entry is only used as a fallback.

## Logs and local chat commands

The supervisor writes the normal runtime log to the bot-owned log directory and also prints the same events to the console.

The default locations are:

```text
<repo>/wow-bot-data/logs/wow-bot.log
<repo>/wow-bot-data/logs/action-<ACCOUNT>-<timestamp>-<pid>-<unique>.jsonl
<repo>/wow-bot-data/logs/navigation/<LANE_ID>.jsonl
<repo>/wow-bot-data/logs/movement-heartbeats/<LANE_ID>.jsonl
<repo>/wow-bot-data/logs/transitions/<LANE_ID>.jsonl
<repo>/wow-bot-data/logs/network/<LANE_ID>.jsonl
<repo>/wow-bot-data/logs/proxy/sessions/<LANE_ID>.jsonl
<repo>/wow-bot-data/logs/proxy/movement/<LANE_ID>.jsonl
```

If `WOW_BOT_HOME` is set, the log directory is `$WOW_BOT_HOME/logs/` instead.

Configured-account chat commands such as `.bot on`, `.bot off`, `.bot status`, `.bot help`, `.log start`, `.log stop`, `.log status`, and `.log mark` are consumed by the proxy and are not forwarded to AzerothCore. Each recognized command is printed to the supervisor console and written to `wow-bot.log`.

`.log start` creates a per-account JSONL packet/action trace in the same log directory. The console prints the exact path. `.log status` prints whether action logging is active and its path. `.log stop` closes the trace and prints its path.

With actual current attended bot ownership, valid client AFK chat requests
and ordinary sit requests are suppressed in the client-to-server direction.
Stand, other posture and all genuine server updates are unchanged. Deliberate
AFK or sit remains available when the player takes manual ownership.
See [manual control during a route](docs/MOVEMENT_QUALITY.md#manual-control-during-a-route)
for the scope and current verification limit.

The supervisor also enables six metadata-only JSONL diagnostic streams. Each
stream has a separate file for each lane ID. Worker processes receive their four
file paths through internal environment settings. The proxy uses the two paths
under `proxy/`:

- `navigation/<LANE_ID>.jsonl` records selected movement steps and navigation
  rejections.
- `movement-heartbeats/<LANE_ID>.jsonl` records bounded movement progress
  heartbeats.
- `transitions/<LANE_ID>.jsonl` records authoritative state, mission,
  activation, pause, ownership, and movement-fence changes.
- `network/<LANE_ID>.jsonl` records worker control connection results, action
  transport results, and session-state messages. It does not record every
  packet.
- `proxy/sessions/<LANE_ID>.jsonl` records upstream session and worker-action
  outcomes.
- `proxy/movement/<LANE_ID>.jsonl` records movement ownership and command
  outcomes.

Every record has `record_type`, `format_version`, `unix_ms`, `sequence`, `run_id`,
and `lane` fields. `unix_ms` is a Unix timestamp in milliseconds. `sequence`
increases within each file for each run. `run_id` is shared by the supervisor, workers, and
proxy during one supervisor run. Event-specific fields contain identifiers,
state flags, outcomes, durations, and reason labels. They do not contain
credentials, chat text, Warden contents, or raw packet bodies. Record calls use
a bounded nonblocking queue; a full queue drops diagnostics and reports the
drop count in the runtime log. Navigation and movement heartbeat streams flush
the first record and then in batches. Other streams flush every record.

## Quest command visibility

`.bot quest` is not considered successful only because the proxy accepted the command. A runnable lane reports mission installation and then either emits quest protocol actions or an explicit `mission scheduler waiting` reason. With an available quest giver in interaction range, the first supported autonomous path queries quest-giver status, opens the giver, parses the authoritative quest list, and sends a validated quest-accept request.

### Worker binary discovery

When running from a source checkout, `cargo run -p wow-bot-supervisor` asks Cargo to verify or build the current worker before launching it. Packaged builds expect `wow-bot-worker` beside the supervisor executable. `--worker-bin <path>` remains available as an override. Build or deploy both binaries together: the private worker protocol is version 17 (the separate envelope protocol version is 1). Version 17 carries typed environmental damage observations. Rebuild the matching `wowctl` as well; unsent debug commands still require an expiry. When movement or observation diagnostics change, older captures do not acquire the new evidence fields.

## Project details and generated runtime data

See [Project details](docs/PROJECT_DETAILS.md) for the runtime design and current limits. Use [Testing](docs/TESTING.md) for live checks before treating a gameplay path as verified.

After the AzerothCore data root is validated, the supervisor reads the external `dbc/`, `maps/`, `vmaps/`, and `mmaps/` directories and writes a derived asset manifest to:

```text
wow-bot-data/generated/runtime-assets.json
```

The AzerothCore data tree is read-only. The generated manifest contains source paths, file counts, modification metadata, and discovered map IDs. It is static guidance/provenance only and never proves that a live NPC, quest, or game object exists.

Configured world sessions now use the real `CMSG_PLAYER_LOGIN` character GUID and AzerothCore `SMSG_LOGIN_VERIFY_WORLD` position. Tentacli's WotLK object processor also projects visible object updates into the owning worker's authoritative reducer.


## macOS first-run folder picker

On macOS, the supervisor uses a short-lived native AppleScript folder chooser for first-run AzerothCore data selection. This avoids attaching the long-running terminal supervisor to an `NSApplication` dialog lifecycle. After selection, the chooser exits and the supervisor continues normally.


### Runtime data selection

The runtime uses the `data_dir` from `config.toml` as read-only AzerothCore input. The selected source directory is read-only; generated bot data stays under `wow-bot-data/`.

### Quest execution diagnostics

Quest mode now distinguishes live interaction authority from static search guidance. AzerothCore-derived static coordinates are used only to approach/search an area. Actual attack, loot, game-object use, quest-giver interaction, and turn-in require a live authoritative entity GUID from the configured WorldSession.

For item quests, the worker derives current counts from Tentacli item/container objects owned by the active character. For completed quests, the worker follows AzerothCore's request-items and offer-reward dialogs before considering turn-in complete.


### Quest item, gather, and controlled-unit objectives

Quest collection objectives use live inventory counts from item/container objects owned by the configured character. AzerothCore-derived loot and spawn metadata are search guidance only; the bot still requires a live creature or game-object GUID before it attacks, loots, gathers, or interacts.

Special controlled-unit quests use a separate active-mover state. The runtime observes the controlled GUID, its position and movement flags, and the controlled action bar from server packets. For Eye-of-Acherus-style objectives, the resolver can select an observed applicable controlled ability for a live objective marker instead of treating the marker as a normal combat target. Bot-controlled movement uses the controlled mover while that state is authoritative.

Generic quests that require using a quest item on a target are not yet treated as the same thing as item collection. They remain a separate incomplete action semantic and must not be reported as supported only because inventory counting works.

## Shared movement and scripted quest behavior

Ground quest movement requires the worker's `--maps-dir` path. Unrouted ground movement samples the selected read-only AzerothCore `maps/` terrain at each step and fails closed if terrain cannot be sampled or a vertical discontinuity is unsafe. Routed ground movement uses the Detour/MMAP corridor surface for height, so unrelated raw terrain does not replace a valid route floor. Neither path invents airborne movement when its vertical authority is unavailable.

Controlled movers with authoritative flying/can-fly/disable-gravity flags use the same movement controller in flight mode. This is the path used by the Eye of Acherus flow for quest 12641.

Scripted quest mechanics currently include:
- quest 5441 (Lazy Peons): authoritative backpack item instance -> targeted item-use spell -> wait for objective credit;
- quest 12641 (Death Comes From On High): spell-targeted quest control-object activation -> wait for authoritative controlled mover -> controlled flight -> observed controlled ability -> wait for objective credit.

## Shared spatial preconditions

Targeted actions now use one canonical spatial pipeline:

```text
range -> authoritative LOS/range recovery -> facing -> action
```

When the target is out of range, the original action becomes the resume intent of owned movement work. When AzerothCore reports `SPELL_FAILED_LINE_OF_SIGHT`, `SPELL_FAILED_OUT_OF_RANGE`, or `SPELL_FAILED_TOO_CLOSE` for a recent bot-targeted spell/item-use/control cast, the same shared spatial layer performs deterministic repositioning through the normal movement controller. If only facing is missing, the worker emits `MSG_MOVE_SET_FACING` through the same movement-generation/transport fencing path and revalidates the original action afterward.

This path is shared by questing (including Lazy Peons and Eye of Acherus), ordinary casts/interactions, gathering, combat, and future group/PvP callers. Mission-specific code should not implement separate range/facing/LOS mechanics.

AzerothCore normally updates the server-side mover orientation without echoing
ordinary movement to the originating session. The worker therefore distinguishes
inbound server observations from local motion written by the bot, an attached
player, or the proxy. Local movement advances the operational pose used by the
shared route planner and action validator; it is not a server acknowledgment.
Ownership, world, movement, mover, and ordering checks still apply.

For eligible ordinary combat on the stationary player, a correlated successful
facing write can release the local facing gate through a target-scoped
revalidation before the existing one-second deadline, retaining range and
authority checks. This is recorded as `written_fallback`, never authoritative
orientation confirmation. Quest-facing
preparation retains its conservative server-observation and bounded timeout
rules, including the stricter en-route giver check. Quest credit, inventory,
and rewards still require matching server evidence. See the
[facing and movement diagnostics](docs/FACING_AND_MOVEMENT_DIAGNOSTICS.md#current-facing-and-movement-provenance)
for the current evidence fields and verification limits.

### Bot memory status

The runtime keeps authoritative and mission state in RAM, plus persistent logs and configuration. The separate private specialization preference store under `state/development/` retains an eligible first character assignment across restarts; it stores preference, not observed talent ranks. See [character development settings](docs/CONFIGURATION.md#intended-specialization-and-automatic-first-assignment). The configured dedicated MySQL memory database supports bounded, confirmed death-risk evidence for the current server, account, and authoritative character GUID. The worker can load unexpired evidence after a restart. Other gameplay state, predicted movement, and general learned facts are not stored by this feature. The supervisor and worker verify secure backend readiness before startup when `memory.required` is true; absent or unusable optional storage is explicitly reported as degraded. Existing local risk handling continues without waiting on database I/O. The protected explicit `.bot forget` command reports local and current-character durable clear outcomes separately from its existing legacy bot-ID clear. It does not automatically migrate or clear legacy data at startup. Do not confuse action logs or static world knowledge with durable bot memory.


### Multi-level ground navigation

Routed ground movement treats the Detour/MMAP corridor as the vertical authority. Route points retain optional `RouteSurface` identities (map/tile/polygon), and small execution steps are re-projected onto adjacent authorized route polygons when possible. Raw `maps/` terrain is a height source, not permission for engine-owned ordinary ground movement without MMAP coverage, and does not overwrite a valid routed cave/bridge/interior floor. The resolved configured VMAP directory is passed to the worker; legacy standalone use without an explicit root keeps the sibling-directory fallback. VMAP provides physical floor support and independent static swept-body clearance against loaded M2/WMO geometry. It does not establish dynamic collision clearance. See [movement validation limits](docs/LOCAL_NAVIGATION_VISION.md). This prevents stacked geometry from being snapped onto an unrelated outdoor terrain layer.
