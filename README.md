# wow-bot

A Rust-based World of Warcraft bot project for AzerothCore, with quest automation, navigation, and a supervisor that manages multiple account workers.

The project targets the Wrath of the Lich King protocol through Tentacli. It uses server observations for authoritative gameplay state and action validation. Successfully written local movement is tracked separately as an operational prediction, not as server confirmation.

**Windows testers** can start with the [Windows x64 guide](docs/WINDOWS.md). It covers the downloadable build, PowerShell setup and offline checks.

## Current guides

| Task | Guide |
| --- | --- |
| Set up a private test | [Running](RUNNING.md) and [configuration](docs/CONFIGURATION.md) |
| Check login, turning, stops and ground height | [Movement quality](docs/MOVEMENT_QUALITY.md) and [local navigation vision](docs/LOCAL_NAVIGATION_VISION.md) |
| Understand facing, local movement and server evidence | [Facing and movement diagnostics](docs/FACING_AND_MOVEMENT_DIAGNOSTICS.md#current-facing-and-movement-provenance) |
| Diagnose an empty main hand or skipped gear | [Equipment reports](docs/WOWCTL.md#equipment-and-unarmed-warrior-recovery) and [selection rules](docs/PROJECT_DETAILS.md#equipment-decisions) |
| Understand travel with an empty quest journal | [Quest hub search](docs/QUEST_AUTONOMY.md#empty-journal-hub-search) |
| Review quest credit, turn-ins and exploration | [Quest capabilities](docs/QUEST_CAPABILITY_MATRIX.md) |
| Inspect survival, watchdog, facing and scheduler decisions | [CLI reference](docs/WOWCTL.md) |
| Run regression checks | [Testing](docs/TESTING.md) |

## Project status

This project is under development. See [Project details](docs/PROJECT_DETAILS.md) for the runtime design, implemented paths, and known gaps.
See [Capability traceability](docs/TRACEABILITY.md) for implementation and verification status by baseline specification.
The [current lifecycle and data consistency repair](docs/AUDIT_FIXES.md#current-lifecycle-and-data-consistency-repair)
summarizes the offline-checked safety, scheduler, ownership, and service changes,
including the remaining collision and live-verification limits.

The current facing path distinguishes a successful local write from an inbound
server heading. Ordinary combat can reuse a fenced local turn for revalidation
without waiting for a routine self-echo that AzerothCore does not normally send.
The shared state and navigation layer retains local movement provenance; only
genuine inbound evidence can confirm facing or gameplay outcomes. The earlier
combat-facing fix has bounded live evidence; the follow-up movement provenance
implementation has passed offline checks and still needs live verification.
See [verification status](docs/FACING_AND_MOVEMENT_DIAGNOSTICS.md#verification-status).

## Requirements

- Rust and Cargo. Follow the [official Rust installation guide](https://rust-lang.org/tools/install/). The repository selects the stable toolchain with Clippy and rustfmt in `rust-toolchain.toml`.
- Running AzerothCore `authserver` and `worldserver` services.
- An AzerothCore runtime-data directory with non-empty `dbc/`, `maps/`, `vmaps/`, and `mmaps/` directories.
- A WoW account and character on the configured server.
- For headless play on a Warden-enabled AzerothCore server, a local WoW 3.3.5a `Wow.exe` image for supported memory checks.

Cargo uses the vendored Tentacli baseline (16.0.0, upstream revision `8dc29b48`) with the repository's [local parser patches](vendor/tentacli/LOCAL-PATCHES.md), and fetches the other build dependencies as needed.

## Quick start

Keep `config.toml` and `bots.toml` beside the `wow-bot/` directory. The supervisor reads the TOML files directly; it does not require users to edit JSON. An explicit `--config` can also select a JSON configuration. Without it, an existing adjacent `config.toml` is preferred; otherwise the writable runtime root's `config.json` is used.
See [runtime behavior settings](docs/CONFIGURATION.md) for character development, talent-spending opt-in and group loot choices.

Start with [config.example.toml](config.example.toml) and [bots.example.toml](bots.example.toml). Follow the [first run instructions](RUNNING.md#first-run) to set paths and account details. For macOS or Linux, run these commands from the repository root after setup.

```sh
cargo build --release --locked -p wow-bot-supervisor -p wow-bot-worker -p wowctl
./target/release/wow-bot-supervisor --config ../config.toml
```

`config.toml` selects the roster with `bots.roster_file`. A relative roster path is resolved from the directory that contains `config.toml`. Each enabled `[[bots]]` entry starts one account session, and its account name and password come from the matching `[[accounts]]` entry in `bots.toml`.

To supply the runtime-data directory directly:

```sh
cargo run -p wow-bot-supervisor -- --data-root /path/to/azerothcore/data
```

Build and deploy the supervisor, worker, and CLI from the same revision. The worker and supervisor share the private observation protocol; the CLI interprets its diagnostic evidence.

The supervisor checks the upstream services, starts one worker per enabled account, and starts the proxy listeners. See [RUNNING.md](RUNNING.md) for setup options, connection behavior, and diagnostics. See [wowctl](docs/WOWCTL.md) for local structured diagnostics, read-only inspection, and operator controls.

## Bot control

In a configured account's chat session through the proxy, use:

| Command | Purpose |
| --- | --- |
| `.bot on` | Enable control and keep the current mission. An idle character stays idle. |
| `.bot auto` | Replace the mission with the unattended default (questing with chat permission) and enable control. |
| `.bot off` | Disable bot control. |
| `.bot status` | Show bot status. |
| `.bot help` | Show bot and log commands in game. |
| `.bot quest` | Request the quest mission. |
| `.log start` | Start a packet/action trace. |
| `.log status` | Show trace status and its path. |
| `.log stop` | Stop the trace. |

When the supervisor runs in an interactive terminal, type `.bot` or `.bot help` to see bot commands. Use `.bot <command> <character> [arguments]` to select the configured character, for example `.bot on Twarlock`, `.bot gather Twarlock "Copper Vein"`, or `.bot pvp Twarlock bg`. Terminal commands use the same parser and proxy command handling as in-game bot commands. See the [complete .bot command reference](docs/BOT_COMMANDS.md) for all commands, argument conventions, compatibility aliases, and equivalent CLI examples.

For the initial quest smoke test, put the character near an available quest giver, then use `.bot quest` (mission commands enable automation automatically). See [Testing](docs/TESTING.md) for expected events and live test procedures.

## Runtime files

By default, writable runtime files are stored in `wow-bot-data/`. Service executables, launchd files, and console output are stored in `tmp/`:

```text
wow-bot-data/
  logs/
  generated/
  cache/
  state/
    development/  # private character specialization preferences
tmp/
  bin-<uid>/
  logs/
  service/
```

Set `WOW_BOT_HOME` to use another writable root. The main log is `wow-bot-data/logs/wow-bot.log`. Runtime and temporary files are excluded from Git.

The AzerothCore data directory is a separate, read-only input.

`config.example.json` is generated from the Rust configuration defaults. After changing those defaults, regenerate the example from the workspace root:

```sh
cargo run -p wow-infra --example generate-config-example
```

## Repository layout

| Path | Purpose |
| --- | --- |
| `apps/wow-supervisor/` | Setup and supervisor executable. |
| `apps/wow-worker/` | Account worker executable. |
| `crates/wow-proxy/` | Auth/world relay and session control. |
| `crates/wow-supervisor/` | Worker management and supervision. |
| `crates/wow-control-proto/` | Control messages between processes. |
| `crates/wow-domain/`, `crates/wow-state/` | Shared types, server-observed game state, and source-tagged operational movement. |
| `crates/wow-engine/`, `crates/wow-policy/` | Mission execution, action validation, and gameplay policy. |
| `crates/wow-navigation/` | Routes, terrain, and movement control. |
| `crates/wow-tentacli-adapter/` | Tentacli packet and object integration. |
| `crates/wow-infra/` | Configuration, logging, and supporting services. |
| `tools/world-knowledge-gen/` | World-knowledge generation tool. |
| `docs/` | Project details and live test procedures. |
| `openspec/` | Specifications and change proposals. |

## Development checks

Use the full local and live verification checklist in [Testing](docs/TESTING.md). A successful build does not prove that all gameplay features work; see [Project details](docs/PROJECT_DETAILS.md) for known limits.

### Optional service travel

The TOML `[runtime_tuning.maintenance]` settings `auto_bind_inn_enabled`,
`auto_hearthstone_enabled`, and `auto_mailbox_travel_enabled` default to `false`.
Inn binding requires a current, safe observed innkeeper and a server-confirmed
distant homebind. Hearthstone use requires an authoritative owned item, matching use spell,
and no observed active cooldown, plus a materially shorter same-map repair or
mailbox service journey. Mailbox
detours use recent same-map service memory only when mail is observed and the
mission already authorizes economy, asset transfer, maintenance and movement.
Memory is never authority for interacting with a missing mailbox. No unobserved
homebind or inventory state is guessed.

`auto_taxi_enabled` also defaults to `false`. It is limited to direct,
server-confirmed flights with supported attached or headless flight completion; see [Direct taxis](docs/attended-taxi.md).
