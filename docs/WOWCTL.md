# Local diagnostics with wowctl

Build the CLI from the workspace on macOS, Linux, or Windows. These commands do not start WoW
Bot or connect to a realm.

```sh
cargo build -p wowctl --locked
wowctl capabilities --json
wowctl schema movement_step_rejected --json
wowctl schema bot.snapshot --json
```

Use the executable from the Cargo target directory, or put it on your
PATH. Use `--home /absolute/bot-data` if the workspace is not the current
directory and `WOW_BOT_HOME` is not set.

## Command syntax and selectors

Use the command first, then the bot selector, then any action arguments:

```text
wowctl <group> <verb> [LANE_OR_BOT] [ACTION_ARGUMENTS] [OPTIONS]
wowctl <verb> [LANE_OR_BOT] [OPTIONS]
```

For example, `wowctl bot snapshot 1 --json` or
`wowctl bot snapshot Test4 --json` selects one bot. A numeric lane is the
portable choice for retained evidence and `connection status`, which reads a
lane-specific file rather than contacting the supervisor. Bot aliases are
resolved by a running supervisor; use the exact configured bot ID.

For a command that takes only a bot selector, `--bot Test4` or `--lane 1`
remains an alternative to the positional selector. Specify the target once.
Repeated identical selector values remain accepted for older scripts, but
conflicting values are rejected before dispatch.
Commands with additional positional action arguments keep their required
lane first (`debug emote 1 wave`, `debug hold 1 15`, `chat run 1 '.bot status'`).

Some commands have a positional **identifier rather than a bot selector**.
Use the lane option separately for those that inspect retained/live evidence:

```sh
wowctl quest explain 81 --lane 7 --json
wowctl equipment explain 49778 --offline --lane 1 --json
wowctl schema debug.action_submit --json
```

`quest explain` takes a quest ID; `facing`, `navigation`, `movement`, and
`equipment explain` take a recorded evidence/item identifier. `quest chain`,
`quest prerequisites` (also `prereqs`), `craft recipes`, and `schema` use a
quest ID, recipe filter, or schema topic rather than a lane selector. The
selector-free development/config/generator tools do not need a selected bot.

`--json` requests structured output. `--offline` reads retained evidence
where that command supports it; `--run ID` selects a retained run. Neither
option sends a debug action. `--execute` is required for the typed
`debug action-submit` and action shortcuts; it is not a general read-only or
operator-control flag. `--dry-run` is supported only by the documented
commands and is not a replacement for typed debug-action authorization.

## Native offline tools

These tools use the same `wowctl` binary (`wowctl.exe` on Windows) and
do not need Python, a configured account, or a running bot:

```sh
wowctl debug report --action action.jsonl --diagnostic navigation.jsonl
wowctl benchmark capture --baseline OLD_WOWCTL --candidate NEW_WOWCTL --profile idle --runs 1 --seconds 1
wowctl generate --help
wowctl generate spell-catalog --help
```

The report emits metadata-only JSON. Exit 0 means complete, 2 means partial,
and 1 means an input or output error. Repeat `--diagnostic` up to 12 times
and use `--timeline 0` to omit packet samples. The report never emits
input file names, packet bodies, account IDs, or positions.

The benchmark feeds synthetic logs to the selected binaries' offline capture
command. It compares a digest of retained events and the quality summary.
Use known `wowctl` executables. CPU and peak memory are optional on macOS and
Linux via the system `time` tool; Windows or `--portable` measures elapsed
time and reports unavailable CPU/memory counters as null.

Use `wowctl generate <command> --help` for the exact input and output flags.
Run from a repository checkout for source-relative defaults. With a packaged
binary, supply the stock DBC/SQL input and output paths explicitly. Generation
happens only when requested; the bot ships the existing catalog data.
The `service-files` subcommands are only for the macOS launchd script.

## Development coverage

```sh
wowctl development coverage --json
wowctl development missing --json
wowctl development classes --json
wowctl development regressions --json
```

These four commands read [the checked-in inventory](development-coverage.json)
compiled into the binary. They do not read a runtime home, contact a worker,
or rerun tests. `source_revision` identifies the audited baseline, not the
current checkout or a live build. The checked-in inventory records revision
`b26ecb9`; later code and scoped test changes are not automatically reflected
in its stages. See the current guides and revision-specific verification records
for newer changes. Do not treat the inventory as a complete current feature list.

- `coverage` lists feature rows and counts by highest documented stage.
- `missing` separates implementation/audit gaps from implemented items
  lacking runtime or live evidence. An unaudited behavior is not proven absent.
- `classes` groups class-scoped rows and lists the three stock talent profiles
  for each class. Reviewing a talent build does not verify combat for that profile.
- `regressions` separates documented offline passes from historical gaps that
  need matched evidence. An evidence gap is not a failing test result.

Every row states its scope and cites the evidence for its current stage.
Stages distinguish historical discovery, source audit, implementation, offline
verification, runtime integration verification, and live verification. Keep
feature IDs stable and update the corresponding scope, evidence and next step
when stronger evidence becomes available. Do not advance stages based on a
catalog entry, a dispatched action, or an unrelated test.

## Real-client captures and in-game controls

On macOS or Linux, the CLI can manage the same per-account trace as the
in-game `.log` commands through the owner-only operator socket. Use a numeric
lane or bot alias. This requires a supervisor with capture control support.

```sh
wowctl log start 1 --label npc-visibility
wowctl log mark 1 --label npcs-missing
wowctl log status 1
wowctl log stop 1
```

Start replaces any active capture for that account. Stop flushes the trace
and reports the file location or any incomplete write. Traces can contain
limited packet bodies and positions. Keep the raw files private. A world
packet in the trace means it reached the proxy, not that the client rendered it.

```sh
wowctl chat list
wowctl chat run 1 '.bot status'
wowctl chat run 1 '.bot gather "Copper Vein"' --dry-run
```

`chat run` uses the same parser and handlers as in-game chat. See the
[`.bot` command reference](BOT_COMMANDS.md) for the canonical command forms.
It accepts only recognized local `.bot` and `.log` commands, not ordinary chat or realm GM
commands. Gameplay commands require an attached real client in attended-only
mode. `--dry-run` validates the syntax without contacting the supervisor.
`.bot forget` additionally requires `--confirm-forget` and still honors
the existing debug authorization. These commands never start a supervisor.

## Check the player connection

```sh
wowctl connection status 1 --json
wowctl connection status 1 --offline --json
```

This read-only check uses the latest supervisor report in `state/connection-<lane>.json` on all platforms. Select a numeric lane. Use the same data root as the supervisor. The supervisor replaces the file when observations change and refreshes it every five seconds.

The live check returns exit code 0 when the current supervisor run and open worker generation route are verified and the retained report records a ready worker, ready listeners, and confirmed world entry. This is observed readiness, not a liveness guarantee. It prints the report and returns 9 if verification fails or current route evidence is unavailable. Age is diagnostic only. Exit code 6 indicates missing or invalid evidence. On systems without the local operator control socket, the file remains readable but live readiness is unknown. Offline mode also shows retained observations with live readiness set to null. A run filter must match the latest report.

- `worker_startup_ready` records the startup handshake. `worker_transport_ready`
  requires a current-generation Ready event and open command route;
  `engine_snapshot_current_generation_observed` separately records retained evidence
  matching the run, lane and worker generation (timestamp
  `engine_snapshot_unix_ms`). `worker_ready` combines both observations. Silence
  alone does not revoke startup evidence or prove current liveness.
  These reports are diagnostics, not gameplay authority or proof of a
  successful current action.
- Check `expected_realmlist` and `listeners` against the [client settings](../RUNNING.md#connect-a-player-for-in-game-commands).
- `process_auth_count` and `process_last_auth_unix_ms` reflect configured realm address selections across all accounts since startup. An increase without a bridge can help locate an interrupted login. These counters depend on INFO events.
- `player_bridge` comes from player ownership. A player bridge confirms configured authentication for that lane. Without this evidence, account matching and transparent routing remain unknown.
- `in_world` can also be true for a headless session. Check `ready_for_player_commands` for an attended session. This check cannot prove delivery of an individual message.
- `last_local_command` records a limited verb and timestamp from the existing INFO event before command validation. It omits arguments and can refer to an earlier login in the same run. Check `bot_allowed` for the latest permission to act. A pause or pending action can still prevent execution.

## Inspect a running supervisor

```sh
wowctl doctor --json
wowctl bot list --json
wowctl bot snapshot Test4 --include position,position_evidence,navigation,mission --json
wowctl why Test4 --json
wowctl navigation route Test4 --json
wowctl navigation geometry Test4 --json
wowctl movement progress Test4 --json
wowctl debug errors Test4 --json
```

Select a bot by its configured bot ID or numeric lane. The supervisor must
use a build with the operator endpoint. It listens on the owner-only Unix
socket `state/operator/ctl` inside the bot data root. On macOS, use a
short absolute data path if the operating system rejects the socket path.
If a crash leaves the socket in place, verify that every supervisor for
that root has stopped before removing that exact socket. Startup does not
remove an existing socket.

A snapshot is the latest published worker observation. Its age does not
prove freshness of each observation. A reduced player position is the operational pose, not necessarily a
server-confirmed position fix. Read `position_evidence.provenance` and the
movement lifecycle: `server` identifies an inbound server-derived pose;
`bot_prediction`, `player_prediction`, and `proxy_prediction` identify local
writes; `unknown` (or a missing field in older captures) does not prove source.
The movement counters describe locally selected steps, not transmitted or
observed progress. Geometry can be
unavailable, and the route contains a bounded set of remaining waypoints.
Use the evidence and freshness fields rather than assuming every field is
known. A recorded `floor_discontinuity` in navigation geometry identifies
a local step rejection and shows the observed and sampled floor heights.
It does not identify the cause of a server correction. Policy candidate
traces are not available. The `why` command gives
recorded scheduler and decision evidence, not an inferred explanation.
Its `status` includes snapshot availability and age, any recorded
snapshot wait category and hold time, and the latest retained scheduler
wait category for the selected lane/run. Snapshot and historical evidence
are not asserted to be current, and missing observations remain null.

## Inspect quest and memory evidence

```sh
wowctl quest search 7 --json
wowctl quest objectives 7 --json
wowctl quest blockers 7 --json
wowctl memory inspect 7 --json
wowctl quest search 7 --offline --run RUN_ID --json
```

These views read the selected lane and run's worker snapshot. Quest
objectives are server-observed active quest progress. Search and blocker
details appear only when the worker publishes them. Inspecting memory
returns session-scoped counts of remembered trainers and bankers, and,
when recorded, the current snapshot's short-lived death-risk count. This
count may include unexpired advisory risk loaded from persistent storage
for the confirmed character. It does not prove persistence or backend
readiness. The CLI does not expose character IDs, locations, or
individual entries, and never reads or changes a persistent memory store.
Use `evidence` to distinguish `recorded` (which
can have an empty array) from `not_recorded` (`data: null`). A missing snapshot or
a different run is an error, not empty evidence. Offline evidence is
reported as stale and cannot confirm current state.

## Professions and crafting

```sh
wowctl character professions Test4 --json
wowctl craft recipes "Minor Healing Potion" --offline --json
wowctl craft recipes 171 --offline --json
```

The catalog lists reviewed stock recipes by spell ID, partial name or
profession skill ID. It does not say the selected character has learned a
recipe. On an approved private realm, `.bot craft 2330` requests one
craft of Minor Healing Potion and replaces the active mission. Use
`.bot gather Skinning` for visible server-confirmed skinnable corpses;
it does not hunt for one. For one local debug craft without changing the
mission, submit one typed debug action:

```sh
wowctl debug action-submit Test4 --execute --action-json '{"type":"craft","recipe":2330}' --json
```

Use `--input action.json` instead of `--action-json` if you prefer a
file. Both routes use the same worker checks. Run
`wowctl schema debug.action_submit --json` to list the supported types.
The debug sender is for the operator, not the offline model preview;
these commands do not enable an LLM provider.

Use these request types with the same debug sender:

| Request | What to supply |
| --- | --- |
| `gather_profession` | `profession` of `mining` or `herbalism` plus an exact `resource` name, or `fishing` or `skinning` with no resource. Confirms mission installation, not loot. |
| `level_profession` | `recipe`, `target_rank`, `max_crafts`, and optional `max_material_copper`. Stops at the target, the craft cap, or unconfirmed output or skill gain. |
| `process_profession_item` | `operation` (`disenchant`, `milling`, `prospecting`), `item`, `item_guid`, `backpack_slot`, and `stack_count`. Confirms input consumption and matching loot, not a specific drop. |
| `enchant_equipment` | Reviewed `spell`, owned `item_guid`, and `expected_current_enchant`. Use zero only for a confirmed empty slot. |
| `vendor_list`, `vendor_buy`, `vendor_sell` | [Read a quote or request a bounded stock vendor transaction](DEBUG_VENDOR_ACTIONS.md). |

For deterministic leveling without the debug sender, use
`.bot profession-level <recipe> <target-rank> <max-crafts>`. For an
in-game copper budget, append `--materials-copper <budget>`. Trainer
purchases still follow configured normal trainer policy; there is no
arbitrary debug trainer-buy command.

The sender checks the current character's known spell, skill, ingredients,
and any required observed tool or station. It does not buy materials by
default. To opt in for one craft, use e.g. `.bot craft 2330 --materials-copper 30`.
The amount is a total budget in **in-game copper**, not a target spend. The
bot buys at most the missing ingredients for the next craft from one
already-nearby vendor, only if a fresh list quotes enough stock for the
whole deficit within that budget. It does not travel, use the auction house,
or accept oversized purchase lots. It waits for the vendor response and
matching observed inventory and copper changes; an ambiguous purchase
stops the mission instead of retrying. It does not move to a crafting station
or retry a dispatched craft after an unknown outcome. Success requires both a matching server cast and an increase in
the expected inventory item. The craft catalog covers direct item recipes;
equipment enchants and processing have separate typed requests.

Profession changes were verified on `290930f`: 787 locked workspace tests
and three local map fixtures passed offline against the then-current
Tentacli 15.3.2 pin. No live realm was contacted.

## Read, follow, and wait

```sh
wowctl events query Test4 --category navigation --since 60s --limit 200 --json
wowctl events tail Test4 --category navigation,movement-heartbeats --follow --jsonl
wowctl events wait Test4 --type movement_step_rejected --json
wowctl events wait Test4 --type movement_route_rejected --since 5s --follow --json
wowctl events query 7 --offline --run RUN_ID --type movement_step_rejected --json
```

`wait` looks for records timestamped at or after command initialization and
exits with code 5 if no match arrives within `--timeout` seconds (default 30).
Use `--since` for explicit lookback. A tail follows until Ctrl-C or an optional
`--timeout`. For captures, `--duration` or `--timeout` sets the measurement
window, not an action timeout. Follow commands pin one run. Restart
the command to select another run. An offline event query requires a numeric
lane. It can select an older run only if records remain in the bounded
scan window. Each lane has one replace-in-place snapshot, not a snapshot
archive. A new run cannot recreate evidence that was not recorded.

Audit data quality in the result or on stderr for streaming JSONL. A scan
reads at most the latest 2 MiB per stream; an individual line is limited
to 128 KiB. A retained query or capture includes at most 8 MiB of serialized records. Missing streams, sequence gaps, resets, partial lines and
clipping are reported separately. A gap-free scan cannot prove zero
producer drops. Snapshot `dropped_records` is the queue's drop count as
of publication. Rejection records flush their stream on the writer thread
without a later step. Publication remains asynchronous and best-effort
when local storage fails or the diagnostic queue is full.

## Control and configuration

```sh
wowctl bot pause Test4 --dry-run --json
wowctl bot pause Test4 --json
wowctl bot resume Test4 --json
wowctl config effective --json
wowctl config validate --config /absolute/synthetic-config.toml --json
wowctl config diff --config /absolute/synthetic-config.toml --json
```

Control supports the existing pause, resume, auto, manual, quest start
and mission cancel operations. Pause/resume only change the operator pause
reason. A dry run resolves the target but does not dispatch. A queued
acknowledgment is not proof of application. An unknown outcome can mean
the request was applied; inspect state before retrying. The CLI does not
start or stop worker processes or change runtime tuning.

Config inspection does not rewrite the input. Use an already private TOML
and roster. Validation lists known ignored setting keys without their
values and shows the resolved listener binds. Present invalid listener or
limit values are rejected rather than silently replaced with defaults.
Effective config and diff expose selected supervisor settings: tuning,
and worker queue capacity. They do not show the
complete roster, credentials or worker overrides.

## Export and replay

```sh
wowctl debug bundle 7 --offline --run RUN_ID --output shareable-debug --json
wowctl navigation export 7 --offline --run RUN_ID --format svg --output selected-steps.svg --json
wowctl replay run --input local-rejection.json --data-root /absolute/local-map-data --json
wowctl replay verify --input expected.json --candidate actual.json --json
```

The bundle is a metadata-only projection. It does not export free text,
snapshots, coordinates, credentials, chat, or packet bodies. Navigation exports
include only recorded **selected** steps, not rejected steps or actual travel.
Separate movements stay separate: JSON has a `segments` array, GeoJSON places
each segment in its own feature, and SVG draws independent shapes. Local
`events export`, navigation exports and snapshot output are different:
they can contain private runtime observations. Do not share them as
sanitized artifacts. Bundle and export commands refuse to overwrite an
existing output. `debug capture` collects a bounded, timed CLI window. It
is not an automatic background flight recorder.

Capture defaults to `--profile low-impact`: it starts at 100 ms, backs
off while no new records arrive (up to 500 ms), and returns to 100 ms
when events arrive. Use `--profile realtime` for a fixed 100 ms
interval or `--poll-ms 250` for an explicit 100–500 ms override.
The final scan runs at the end of the requested capture duration; sampling cadence does not
discard records. The existing bounded capture and redaction rules apply.
The command result includes CLI-side polling and retained-history counters.

Compare release binaries without a running bot using
`wowctl benchmark capture --baseline OLD_WOWCTL --candidate NEW_WOWCTL --profile test4`.
This runs synthetic streams; it does not read captured player data.


To run a fresh ground step, provide a local rejection JSON object with
`from`, `destination`, `locomotion`, `maximum_step`, `acceptable_range`
and `use_3d_arrival`. The data root must have local `maps/` and `mmaps/`.
This check starts with a fresh controller. It does not recreate a
previous route cursor, a realm session or authoritative arrival.
`replay compare` and `replay verify` compare JSON results. No realm is
required.

Not yet available: automatic failure capture and disk retention profiles,
full deterministic runtime replay, complete candidate scoring, confirmed
movement-arrival metrics, process/performance distributions, runtime
setting updates, Windows named pipes and MCP integration.

## Preview model actions offline

Normal worker missions use deterministic policy; this build does not wire
a live model provider. `wowctl capabilities --json` reports both facts
under `model_execution`, separately from the offline preview and runner.

The debug action preview does not pick a provider, connect to a worker, or
send an action. Supply a JSON proposal and a separate, developer-owned
synthetic state fixture. Keep the fixture out of the model's control.

```sh
wowctl schema debug.action_preview --json
wowctl debug action-preview --offline --fixture state.json --input proposal.json --json
```

For a synthetic backpack-item test, use this fixture and proposal. These
are fabricated item and instance identifiers, not a live Hearthstone:

```json
{
  "version": 1,
  "revision": 7,
  "in_world": true,
  "stage": "act",
  "allow_item": true,
  "backpack": [{"item": 12, "guid": 34, "slot": 2, "count": 1}]
}
```

```json
{
  "version": 1,
  "observed_revision": 7,
  "action": {"type": "use_backpack_item", "item": 12, "guid": 34, "slot": 2}
}
```

The production validator checks the proposal as an LLM action, not as an
operator action. The preview supports movement, stop, a known self-cast,
and use of an observed backpack item. State revision, activation stage,
permissions, and item-instance checks can reject a proposal. The preview
always reports `dispatched: false`. A `would_accept` result does not confirm
a cast, cooldown, server response, route, or arrival. The command does not
reconnect a session or accept raw commands, packets, or authentication
operations.

### Run the in-process debug hooks

Use `action-run` when you want to exercise a sequence, not just preview a
proposal. The input is a versioned list of proposals. The runner validates
one proposal at a time, then feeds a synthetic observation into the state
reducer. If a proposal fails, the runner stops before later actions.
Everything stays in the CLI process.

```sh
wowctl schema debug.action_run --json
wowctl debug action-run --offline \
  --fixture apps/wow-cli/tests/fixtures/mock-actions-state.json \
  --input apps/wow-cli/tests/fixtures/mock-actions-script.json --json
```

The example moves to a synthetic position, finishes a mock self-cast,
then uses a fixture item to return to the configured mock home. Each step
shows the resulting position and revision. A movement observation
advances the revision once. A cast advances it twice, once
for the start and once for the finish. Use the revision from the last
observation for the next proposal. A script accepts at most 64 proposals.

The return-home hook requires a matching backpack instance, a fixture
destination, and a modeled channel result. The fixture can report
`interrupted`, `finished_no_arrival`, or `arrived`. An interrupted channel
or completion without a separate arrival observation stops the script
without changing position. Channel start and end each advance the
revision; an arrival advances it once more. The duration is simulated,
not wall-clock time or a measurement of the live game's channel.

The hook does not model pathing, collision, cooldowns, or server
acceptance; `dispatched` is always false. Do not use the example as
evidence of movement or a Hearthstone cast on a live realm.

### Submit one live debug action (off by default)

The supervisor must be started with `--enable-debug-actions`. This flag
does not log in a worker or give it new gameplay permissions. It exposes
one typed operator request through the existing private socket. To wait
for a normal client login instead of starting automatic bot sessions,
also pass `--attended-only` to the supervisor. This leaves login and
realm protection checks unchanged. The worker
still requires an authorized in-world session and bot ownership. The CLI
checks a snapshot no more than two seconds old and pins the request to the current run and worker generation. An unsent CLI command expires after five seconds. The worker rejects
a paused lane, human control, or an existing cast it cannot safely interrupt.
Use this on an approved private test realm.

```sh
wowctl schema debug.action_submit --json
wowctl debug action-submit 1 --execute --input action.json --json
# Equivalent action admission using inline JSON instead of a file:
wowctl debug action-submit 1 --execute --action-json '{"type":"emote","emote":"wave"}' --json
```

The selector comes before action arguments. Submit exactly one of `--input`
(file) or `--action-json` (inline JSON); typed shortcuts below already supply
an action and do not take either input flag. The request is still one action.

For a known self-cast, the action has the form
`{"type":"cast_self","spell":41}`. Here `41` is an example, not a spell
recommendation. Backpack item use requires an observed item ID, instance
GUID, slot, on-use spell ID, and an expected arrival position (a map,
`point` with `x`, `y`, and `z`, and an orientation). Use only observations
from the current character; do not guess identifiers or coordinates.

Other requests use the same local socket and permission checks:

- `{"type":"fish"}` performs one cast with the known spell and an observed
  equipped fishing pole. It reports only the cast result. It never clicks a
  bobber or collects loot. Use the fishing mission for that full flow.
- `{"type":"pet_follow","pet":123}` recalls the observed living, owned pet
  of a calm character. Replace `123` with the current pet GUID. A terminal
  `transport_accepted` means the proxy accepted the command for routing,
  not that the pet actually moved.
- `{"type":"emote","emote":"wave"}` requests one self emote for the selected
  authorized character. Supported names are `wave`, `bow`, `cheer`, `clap`,
  `laugh`, `salute`, `dance`, and `shrug`. There is no target, free-form text,
  numeric ID, or repeat count. A terminal `transport_accepted` reports the
  proxy accepted the command for routing; the visible animation is unconfirmed.

For example, with an already authorized debug-enabled supervisor on your private
realm and a fresh lane snapshot:

```sh
wowctl debug emote 1 wave --execute --json
# Equivalent typed JSON request:
wowctl debug action-submit 1 --execute --action-json '{"type":"emote","emote":"wave"}' --json
```

Replace `1` with the exact lane or bot selector. This uses the existing
one-request admission and receipt path, and does not grant additional authority.

Other one-request local debug controls use the same explicit opt-in and
fresh selected lane:

```sh
wowctl debug hold 1 15 --execute --json
wowctl debug sit 1 --execute --json
wowctl debug stand 1 --execute --json
wowctl debug replan-route 1 --execute --json
wowctl why 1 --json
```

`hold` takes 1–30 seconds; urgent safety/recovery can preempt it. A terminal
`hold_armed` means the local scheduler armed the hold, not physical stopping.
Sit/stand request one posture change, not a persistent mode; `transport_accepted`
does not confirm posture. A terminal `replan_requested` means the route was
invalidated while preserving the existing destination, not that a new route was
found or that the character arrived. These are not gameplay confirmation.
Selected-member debug follow is not available; ordinary party follow remains
in the normal group policy.
`why` is read-only and requires no debug authorization. JSON
equivalents are `{"type":"hold","seconds":15}`,
`{"type":"posture","posture":"sit"}`, `{"type":"posture","posture":"stand"}`,
and `{"type":"replan_route"}`.

Automatic self-resurrection, Quest 287 exploration, and the bobber
interaction stay in the normal policy loop; the debug sender cannot force
them or send raw packets.

A queue acknowledgment does not mean the worker executed the action.
The CLI watches the correlated receipt for up to `--timeout` seconds (1–60,
default 40). If no result arrives, the outcome is unknown. This wait does
not cancel or repeat a submitted action. Use the returned request ID to inspect
that same request or list recent receipts:

```sh
wowctl debug action-status 1 --request-id 123 --json
wowctl debug action-history 1 --limit 20 --json
```

`123` is an illustrative request ID; replace it with the returned ID. These
receipt queries are read-only and do not require `--execute`. If a request’s
outcome is unknown, inspect the worker before retrying. A self-cast finish
is the observed cast result, not proof it affected a target. A Hearthstone
channel finish alone does not confirm arrival. After the matching spell fires,
the worker accepts a matching world change. For a same-map transfer, the
worker can also confirm a matching player position during the movement
suspension if control returns to the same owner within two seconds of spell
execution. A position update outside that sequence cannot confirm arrival.
If bot-owned movement must stop first, the worker waits for the normal
transport acknowledgment and revalidates before sending the action.
Neither the command nor its tests alter login, realm protections, or player
takeover rules. The offline fixture commands above do not
require the supervisor flag and do not dispatch.


### Profession selection and visibility

`wowctl character professions <lane> --json` shows observed profession names
and ranks and the lane's configured choices. An unobserved skill table reports
`observed: false` and `trained: null`, not an empty list of learned professions.
The existing `character skills` command still shows the general skill table.

For the normal TOML service configuration, merge these settings into the
existing `config.toml`:

```toml
[runtime_tuning.maintenance]
auto_professions_enabled = true

[runtime_tuning.maintenance.professions]
primary = ["jewelcrafting", "mining"]
first_aid = true
```

If launching explicitly with a JSON configuration, use the equivalent
`runtime.runtime_tuning.maintenance.professions` keys.

Primary choices are `alchemy`, `blacksmithing`, `enchanting`, `engineering`,
`herbalism`, `inscription`, `jewelcrafting`, `leatherworking`, `mining`,
`skinning`, and `tailoring`. Omit `primary` to retain class-based defaults, or
use `[]` to prevent automatic training of new primary professions. Already
learned primaries stay in place; choices only fill free slots in order, and
never exceed the normal two-primary limit. Cooking and Fishing keep their
existing behavior. First Aid is opt-in and can only use an already-observed,
eligible trainer offer; it never initiates a trainer-list request or a detour.
Trainer availability and prerequisites still depend on the observed game state.

### Recorded quest priorities and decisions

`wowctl quest priorities 7` lists recorded work selections.
`wowctl quest plan 7` shows the latest recorded selection, not a
prediction or proof the worker is still executing it. `wowctl quest turn-ins 7` adds recorded turn-in outcomes when the worker attributed them to
a quest. `wowctl quest explain 81 --lane 7` filters the retained evidence to
quest 81. Each view accepts `--offline --run <id>`, reports diagnostic quality,
and uses `not_observed` when the retained history cannot answer the question.
The CLI does not rerun quest selection or infer unrecorded alternatives.

### Facing, scheduler, and route evidence

`wowctl facing summary` counts recorded terminal outcomes; `facing history`
shows the retained events. `facing explain <id>` matches a facing action ID
or the recorded blocked action ID and includes any explicitly linked retry.
`facing_confirmations` counts genuine matching server-derived heading evidence;
`facing_written_fallbacks` counts eligible locally written turns used for combat
revalidation. These are distinct from `facing_timeouts` and `facing_cancellations`.
`local_write_received` does not imply `authoritatively_confirmed`. Current
`orientation_samples` separates server samples (`total`) from
`local_predictions`; neither count is a count of all raw movement packets.
The fields are unavailable in older captures that did not retain provenance.

`wowctl scheduler deadlines` shows recorded deadline observations and their
wake sources. `scheduler latency` summarizes recorded overshoot by gate; it
does not claim a lane had no delays when the retained window has no samples.

`wowctl navigation failures` shows recorded failures and route deferrals;
`navigation explain <movement-id>` selects only evidence for that movement.
These commands accept the usual lane and historical run selection. For example:
`wowctl facing explain 17 --offline --lane 7 --run RUN_ID --json`.

`movement reconciliation`, `movement continuity`, and `movement explain <id>`
show local `projected` and inbound `observed` lifecycle evidence separately.
Check `projected_after_dispatch`, `observed_after_dispatch`,
`projected_position`, `observed_position`, and `provenance` before interpreting
arrival. A local operational arrival or successful write does not establish
server-confirmed arrival. See [Facing and movement diagnostics](FACING_AND_MOVEMENT_DIAGNOSTICS.md)
for outcome meanings and evidence limits.

### Diagnose a lane and compare runs

```sh
wowctl diagnose 4 --json
wowctl diagnose 4 --home "$DATA" --run "$RUN" --json
wowctl compare 4 --home "$DATA" --before "$OLD" --after "$RUN" --json
```

Use `--before-home "$OLD_DATA"` after `compare` if the earlier run has a
separate data root. Comparison reads local files only. Each report uses the
specified lane and run. Only a matching snapshot supplies quests ready for
turn-in. The report includes the snapshot time and the event time range.

These one-shot reads inspect up to 16 MiB of transitions and 2 MiB per other
stream. They discard authoritative-state-change and local-reduction rows after sequence checks. Check
`quality` for truncation, missing streams and gaps. Counts describe observed
events. An unmatched request can result from an incomplete window.
A missing orientation classification or deadline summary is null. Facing
terminal-sample statistics count written fallbacks separately from genuine
confirmations, timeout fallbacks, and cancellations.
`identity` uses retained worker startup records. The Git revision is the
worker's build-time checkout HEAD, not proof of an unmodified tree. Old or
clipped runs may not identify the build. The worker diagnostic schema and the
CLI report format are versioned separately.

Rates use the retained event span, not character uptime; percentages use the
reported sample counts. Missing evidence or a zero denominator yields null.
`mission_progress.latest_milestones` shows retained quest credit increases,
quests newly ready to turn in, authoritative quest completions, and giver
responses, with age relative to the last retained event. The historical JSON
key `last_reward` is preserved for compatibility and now explicitly identifies
`authoritative_quest_completion` evidence with `reward_item_receipt: unverified`.
New records use `quest_completion_confirmed`; older `quest_reward_confirmed`
records have the same completion-only meaning. Neither confirms that a selected
item entered inventory. A giver response is not a reward, and initial journal
hydration and ordinary removal are not credit or completion evidence. Older
captures cannot be retroactively filled in.

`action_lifecycle` distinguishes worker dispatch from transport evidence; a
transport acceptance does not establish a gameplay effect. New worker startup
records identify the same worker across the transition and network streams,
so a sent action can be matched to its own retained receipt even across
worker restarts. Missing receipts do not imply failure. Debug terminal receipts
are reported separately. Repeated failures
are grouped by observed work ID (or movement ID), purpose, and classification.
The keys in `after_minus_before` and `normalized_after_minus_before` are
JSON pointers. A missing operand gives null. Compare similar workloads
before attributing a change to code.

### Survival and recovery

```sh
wowctl survival explain 4 --json
wowctl survival threats 4 --json
wowctl survival flee 4 --json
wowctl survival recovery 4 --json
wowctl survival pet 4 --json
wowctl survival decisions 4 --limit 50 --json
```

For saved evidence, use `--offline --run RUN_ID` with the matching data
directory. The assessment age is the age of the worker's policy evaluation
when the snapshot was taken, not the age of the underlying entity positions.
The candidate routes are not proof that a route is currently safe.
`survival decisions` projects retained survival reassessments, recovery
dispatches and selected escape/death records; a dispatch is not an outcome.
Historical feature classifications are in
[the historical commit audit](HISTORICAL_FEATURE_COMMIT_AUDIT.md).

### Retained movement and watchdog evidence

See the [movement guide](MOVEMENT_QUALITY.md) for units, limits and observer checks. Use a numeric lane with saved evidence. Windows selects the file reader automatically for these reports, facing, navigation evidence, scheduler, watchdog, survival, quest explain and progress reports. Other file queries can require `--offline`. Unix live controls require an active supervisor. On Windows use the [supervisor terminal](WINDOWS.md). The CLI reports `local_controls_unsupported` for socket requests.

```sh
wowctl movement quality 1 --offline --json
wowctl movement transitions 1 --offline --json
wowctl movement turns 1 --offline --json
wowctl movement terrain 1 --offline --json
wowctl movement interruptions 1 --offline --json
```

Old runs can lack stop reasons and surface height fields. A selected step does not confirm arrival.

All commands accept `--offline --lane <lane> --run <run> --json` and the
standard retained-row limit. They read existing local diagnostics only.

- `movement explain <movement-id>`: recorded planning, dispatch, receipt,
  observed progress, arrival, and failure evidence for the selected ID.
- `movement continuity`: reported position progress, arrivals and stalls.
  This is not a continuous trajectory or an independent server replay.
- `movement reconciliation`: dispatch, transport, and position evidence.
  Worker dispatch means enqueue; transport acceptance is not arrival or a
  server acknowledgment of position. A missing downstream stage is unknown.
- `movement stalls`: recorded stalls and recovery outcomes. An empty window
  does not establish that no stall occurred.
- `navigation surfaces`: retained step status and bounded geometry samples
  where present, not a fresh surface probe. A selected step typically has no
  geometry attached, and a cached sample has its own reported age.
- `navigation alternatives`: recorded quest work candidates and quest-search
  detour requests. A request is not a route candidate list or proof of routing.
- `watchdog status` / `watchdog history`: latest retained watchdog notice or
  retained notices. These observations aren't an instruction to retry. Route
  keys omit positional cells in this view; they are not unique route IDs.

The commands keep recorded evidence separate from unavailable evidence. Use
`quality` to check truncated, missing or partial inputs. Bundles stay
metadata-only; these local evidence payloads are not added to bundle exports.

### Operator pause-channel status

Live `status`, `health`, `doctor`, and `bot list` reports may include
`pause_command_route` for each selected lane: `open`, `closed`, or `missing`.
An open local channel is not evidence of worker readiness, queue capacity, a
successful action, or applied pause. A closed or missing route cannot admit an
operator pause command. An older supervisor without this field is reported as
`null`, not inferred to be available. This is read-only operator visibility.

### Quest intelligence and progress report

`wowctl progress report 7 --json` (also `quest report`) reads retained
quest evidence. Use `--offline --run <id>` for saved runs and `--since <seconds>`
for a wall-clock lower bound. The report shows both the requested lower bound
and actual retained quest-event bounds. Milestone ages are measured at the
last retained quest event, not against the current clock. The time span is
not time spent questing.
The `scheduler_wait_evidence` object counts retained waiting records with a
specific category versus a missing, blank or generic `other` category. Null
counts mean no such records were retained, not proof of zero idleness. These
counts do not establish current state, the legitimacy of a wait, actual idle
duration, or an alternative action; quest milestone timing is unchanged.

Journal acceptance, objective credit and completion, and the stock reward
confirmation are meaningful milestones. A giver response, selected action,
or confirmed intermediate turn-in step is not itself a reward or meaningful
quest progress. Same-giver acceptance after a reward, when recorded, is not
proof of a quest-chain edge. Counts are retained records, not unique quests
or full-run totals. Acceptance can show an observed zero in a clean,
unfiltered schema-2 retained history; older or clipped histories without
acceptance evidence show `null`. Check `quality` and the window before
comparing runs. Unsupported or unobserved duration breakdowns also show
`null`, not zero.

`quest candidates` shows the latest retained selection and its recorded
alternatives, not all authored quests. `quest blockers` still reports
snapshot blockers and `quest available` shows observed offers.
`quest capabilities` lists the evidence boundaries. `quest chain <id>` and
`quest prerequisites <id>` report unavailable because the current catalog
has no verified chain/prerequisite graph; quest IDs and common givers do
not establish relationships.

### Character specialization evidence

The read-only `wowctl talents status` and `wowctl talents explain` views expose
the retained progression object. Its `specialization_tree` is the observed
active talent tree; `intended_specialization_tree` is a compatible planning
preference, not an observed rank. The lane snapshot also publishes
`gear_intended_specialization_tree` separately for eligible gear ranking.
Inspect current observation provenance and active group, the build and next
point, and the later confirmed rank and free-point balance. A preference,
preview or sent point request is not proof that the server spent the point.
See [configuration](CONFIGURATION.md#intended-specialization-and-automatic-first-assignment).

### Equipment and unarmed warrior recovery

Use the numeric lane from your roster. These commands read retained evidence on Windows, Linux and macOS.

```sh
wowctl equipment status 1 --offline --json
wowctl equipment weapons 1 --offline --json
wowctl equipment proficiencies 1 --offline --json
wowctl equipment candidates 1 --offline --json
wowctl equipment rejected 1 --offline --json
wowctl equipment explain 49778 --offline --lane 1 --json
wowctl equipment recovery 1 --offline --json
wowctl equipment history 1 --offline --json
```

The snapshot lists owned equipment candidates and IDs with missing metadata. A null reason means the character checks passed. The slot comparison, score, retry and safety checks still apply. The rejected view includes pending evidence. Missing snapshots or older runs can lack the new fields.

The policy uses observed talent tree, then compatible intended tree for
actual eligible-slot comparisons. The existing equipment report can still
show generic class scoring before a talent tree is observed; it is not a
complete preview of intended-tree ranking. Item scores are local ranking
heuristics, not observed stats, damage or optimal cap-aware gear. See
[profile sources and limitations](PROJECT_DETAILS.md#specialization-specific-gear-weights).

For a two-handed sword, check skill 55. Skill 43 covers one-handed swords. The skill map gives the observed current and maximum rank. A missing rank with incomplete skill data gives `proficiency_unobserved`. A zero rank or absence from a complete skill list gives `proficiency_missing`. Neither authorizes an equip. New skill observations can change the decision.

When a warrior has a confirmed empty main hand, maintenance ranks a usable main-hand weapon ahead of armor in each source. Bag expansion retains its priority. An eligible backpack upgrade takes precedence over a purchase. Automatic gear spending is limited to the smaller of a quarter of available copper and the amount above the 1,000 copper reserve. When funds are low the bot can still equip owned gear.

History separates `equipment_purchase_selected`, `equipment_selected` and `equipment_observed`. Check slot 15 in the later observation for the expected item ID. Selection alone does not prove purchase or successful equipment. Repeated unconfirmed main-hand selections use delays of 15, 30, 60 and then 120 seconds per item. A filled main hand resets the escalation. Other eligible items can still be selected.

Recovery uses the existing nearby seller and ordinary maintenance opportunities. If no usable weapon is available, the report can show `no_confirmed_main_hand`. The bot can still fight unarmed. This change does not add trainer travel, automatic skill learning or a forced vendor detour.


### Warrior next-swing evidence

In `wowctl combat explain --json`, `next_swing` is separate from other
combat casts. `queued_to_proxy` and `proxy_accepted_awaiting_swing` are
pending states, not evidence of execution. `matching_swing_cast_observed`
means the server reported the same local Warrior and spell rank; it does not
prove the actual target, a hit, or damage. `confirmation_not_observed`
does not authorize another automatic queue. Older snapshots return null.

### Send one debug SAY message

Use a debug build with `debug.enabled` set to true. Start the supervisor with
`--enable-debug-actions` for CLI requests. Check which character owns the
lane before sending. For example, if Twarrior is on lane 5, run

```sh
wowctl debug chat-say 5 'hi' --dry-run
wowctl debug chat-say 5 'hi'
```

The first command checks the text locally. The second sends one SAY request.
For an attached game client, type `.test-say hi` in Say instead. Each
invocation requests a separate message. Both commands are debug only.
A successful write confirms transmission. Check nearby chat for the message
before requesting another send. The headless debug log reports a matching
self echo when observed within ten seconds and omits the message text.
