# .bot command reference

The in-game `.bot` namespace controls the bot worker for the configured
account whose client sends the command through the proxy. These are local
commands, not realm GM commands. A terminal command instead selects an enabled
configured character by name. Both use the same mission parser and handlers.

## Syntax

- In-game chat: `.bot <command> [arguments]`
- Supervisor terminal: `.bot <command> <character> [arguments]`.
  Bare `.bot` and `.bot help` are the terminal help exceptions and take no
  character.
- Local CLI: `wowctl chat run <lane> '<in-game command>'`. See
  [wowctl](WOWCTL.md) for lane selection, dry-run, and its existing safeguards.

Bare `.bot` requests help on either surface. For other commands, use the
exact `.bot` token followed by whitespace and a command name. Do not combine
the tokens (for example, `.botstatus` is not a local bot command). Command
names and group roles are case-insensitive. Recognized commands with invalid
arguments return usage errors. Use the canonical spellings below. Surround
multiword resource names, creature names, and goals with double quotes for
readability, or supply the full unquoted text. If
using surrounding quotes, quote the entire argument and close the quote;
trailing text outside a quoted argument is invalid.
Angle brackets denote required arguments; square brackets denote optional
arguments. Do not type the brackets. A terminal character name comes immediately
after the first command word, before any remaining words or arguments.

## Control and inspection

| In-game command | Purpose |
| --- | --- |
| `.bot status` | Report account control mode, requested mode, phase, attendance, and bot permission. |
| `.bot help` (or bare `.bot`) | List bot and log commands. |
| `.bot on` | Enable bot control without replacing the mission; an idle worker stays idle. |
| `.bot off` | Disable bot control without replacing the mission. |
| `.bot clear` | Replace the current mission with Idle and disable bot control. |
| `.bot auto` | Replace the mission with the unattended questing default, including chat permission, and enable control. |
| `.bot forget` | Clear reconnect and persistent memory for this bot. This destructive operation is restricted to a worker-enabled account with the protected debug configuration; `wowctl chat run` additionally requires the confirmation option documented in the [wowctl reference](WOWCTL.md). |

## Mission selection

Mission commands replace the current mission and enable bot control when
accepted; no preceding `.bot on` is needed. Use `.bot off` to disable control
without replacing the mission and `.bot on` to resume that retained mission.
All actions remain subject to the lane's permissions, observed game state,
and ordinary eligibility checks.

| In-game command | Purpose |
| --- | --- |
| `.bot quest` | Select the Quest mission (without the additional chat permission of `.bot auto`). |
| `.bot gather <resource>` | Gather the supplied resource, e.g. `"Copper Vein"`. |
| `.bot grind [creature]` | Grind the named creature, or use the currently observed target if the name is omitted. |
| `.bot goal <text>` | Select a free-form goal mission. |
| `.bot pvp bg` | Select the battleground mission. |
| `.bot party [role]` | Select a Party mission. |
| `.bot raid [role]` | Select a Raid mission. |

Named grind, including a name captured from the selected creature, uses the
exact creature name. When both levels are observed, the target must be at or
above the player's level. Ordinary neutral creatures additionally require
confirmed living player and target levels and observed attackability; friendly,
unknown, protected or service units are not authorized by this exception.
Without a valid selected creature or explicit name, own-level grind is bounded
to known levels from two below the player through the player's level. All
existing survival and permission checks still apply.

The supported group roles are `auto` (default), `tank`, `healer`, `melee`,
`ranged`, and `support`. The compatibility spelling `heal` remains accepted
for `healer`.

### Professions

| In-game command | Purpose |
| --- | --- |
| `.bot craft <recipe-spell-id> [--materials-copper <budget>]` | Request one craft of a reviewed recipe. |
| `.bot profession-level <recipe-spell-id> <target-rank> <max-crafts> [--materials-copper <budget>]` | Request bounded leveling of one reviewed recipe. |

`levelcraft` is a compatibility alias for `profession-level`. Use the numeric
recipe **spell ID**, not the resulting item ID. Target rank is 1–450 and maximum
crafts is 1–100. The optional material budget is a nonnegative integer amount in
copper; omission defaults to zero, so no material purchases are authorized by
that request. See [wowctl's profession section](WOWCTL.md) for the associated
catalog and inspection commands.

## Same command on each surface

For an example configured character named `Example` on lane 1:

| In-game chat | Supervisor terminal |
| --- | --- |
| `.bot status` | `.bot status Example` |
| `.bot gather "Copper Vein"` | `.bot gather Example "Copper Vein"` |
| `.bot grind` | `.bot grind Example` |
| `.bot party healer` | `.bot party Example healer` |
| `.bot pvp bg` | `.bot pvp Example bg` |
| `.bot craft 2330` | `.bot craft Example 2330` |
| `.bot profession-level 2330 115 12` | `.bot profession-level Example 2330 115 12` |

Use the verbatim in-game form with `wowctl chat run`. To inspect syntax without
contacting the supervisor:

```sh
wowctl chat list
wowctl chat run 1 '.bot status' --dry-run
wowctl chat run 1 '.bot gather "Copper Vein"' --dry-run
```

The in-game help also lists the separate local `.log` namespace, whose
commands are `.log start [label]`, `.log mark [label]`, `.log status`,
`.log stop`, and `.log help`. The supervisor terminal accepts the `.bot`
grammar above; `.log` is not a terminal `.bot` command.
