# Shared environmental risk inputs

The existing encounter and movement recovery policies consume four additional
inputs; there is no second combat or movement controller.

- **Creature rank.** The compact sorted interval table is generated from the
  same reviewed AzerothCore `creature_template.sql` source fingerprint as the
  world catalog. It contains 29,927 known template entries. Normal, rare and
  missing rank evidence are neutral; elite, rare-elite and world-boss ranks
  increase estimated pressure. This is stock reference knowledge, not an
  observation of private-server rank overrides or instance boss flags.
- **Equipment and class.** Observed broken items or very low durability increase
  estimated pressure by up to 40%; unobserved/invalid condition stays neutral.
  The shared class modifier retains the existing ranged profile and adds a
  small conservative adjustment for observed caster hybrid specialization.
  No assumed abilities, gear bonuses or inferred class from a name are used.
  Discretionary pulls use the same inputs without superseding their existing
  level, resource, cluster and direct-defense rules.
- **Ground effects.** A raw dynamic-object observation requires exact area-spell
  type, valid caster/spell/position and bounded radius. Explicit removal and
  world reset clear the object. Re-reading an unchanged accumulated object
  cache does not renew its timestamp, and the stock cast clock is not a
  duration. A harmful field is actionable only with positively observed hostile
  caster reaction, a fresh observation, and a recognized exact spell ID.
  `ground-effect-spells.json` is generated from the reviewed WotLK Spell.dbc
  persistent-area-aura effects and explicit enemy/ally targeting selectors
  (361 known harmful IDs, 25 known ally-only IDs). Script-only, ambiguous and
  custom spell behaviors are not inferred. A still-visible observation older
  than the 30-second decision-age limit is uncertain, not proof of clearance.

- **Environmental damage.** The server environmental-damage log (opcode
  `0x1FC`) uses an exact 21-byte frame: full victim GUID, damage type,
  damage amount, absorbed amount, and resisted amount. The observation
  must match the current player and world. The server provides the damage
  amount after its absorb/resist calculation. This event does not change
  the authoritative health value or identify the center, radius, or extent
  of a hazard.

## Route and survival behavior

Confirmed mapped exposure preempts optional work even if no creature is attacking.
The existing escape machinery proposes bounded grounded candidates; each
candidate must move out of the observed area, avoid other known dangerous
areas and pass the existing route, floor, ownership and step checks.
The normal route planner and current grounded steps also reject a confirmed
intersection while traveling. Temporary blocked routes back off and preserve
ordinary travel goals instead of turning an area spell into a permanent
unreachable-target result. Environmental exits have a finite 160-yard route
cap (100-yard maximum observed radius plus the ordinary 60-yard detour
budget); ordinary combat escape retains its 60-yard cap. Cross-map or uncertain overlapping floor evidence
never invents a hostile area. An already established environmental escape with
relevant uncertain evidence tied to an exact previously confirmed source holds
until fresh evidence establishes clear space or that source is removed or
replaced. World, ownership and mission fences revoke old episode ownership.
Unknown unrelated effects do not invent a
threat. Moving decks, arbitrary vehicle movement, and missing collision
geometry are not treated as verified escape surfaces.

A new harmful type-5 fire event without a mapped area requests a short
departure through the existing checked escape planner. The planner can test
the smallest existing escape ring (16 directions, eight-yard candidate
distance). This distance is not a fire radius. It uses current observed
hostile-route risk and the same grounded, collision, ownership, stop-receipt,
and movement checks. A mapped area takes precedence if it becomes confirmed.
A repeated fire log does not restart an active departure. If a checked route
is unavailable or the departure ends, the attempt releases its work. New
harmful evidence can request another attempt. Neither a completed departure
nor the absence of another log proves that the fire is clear. Other
environmental damage types, zero-damage logs, and decorative objects without
harm evidence do not request this fire departure.

Code regressions cover rank lookup integrity, neutral and bounded pressure,
confirmed optional-pull gating and direct defense, observation freshness,
explicit removal and world reset, same-floor segment intersection, outward
escape, no-attacker retreat, and temporary route handoff. The source generators
are `tools/generate_creature_rank_catalog.py` and
`tools/generate_ground_effect_spells.py`.
