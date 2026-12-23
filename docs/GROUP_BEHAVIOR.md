# Party behavior

Party and raid missions use current, observed server group membership. A
malformed or unsupported roster invalidates coordination evidence; it does not
confirm a departure. A valid stock leave record, uninvite, or destruction
observation confirms the departure. World transitions invalidate local roster
evidence for a previously observed group until it is refreshed.

## Roles and cohesion

- Explicit compatible roles take precedence. Auto uses compatible observed class,
  talent specialization, and the server's own-member role assignment where
  available. Unknown Auto remains neutral rather than guessing a hybrid role.
  A known incompatible explicit role pauses discretionary group work.
- Non-tanks prefer an observed living assigned tank, then the leader, then a
  visible living party member. A leader does not chase arbitrary followers.
  A non-tank leader can still follow an assigned tank.
- The role-specific follow distance is maintained by the common route planner.
  Following requires an observed eligible member, local navigation data, and
  ordinary grounded movement authority. It uses the same local vision,
  environmental hazard checks, path validation, and bounded movement recovery
  as other owned routes.
- Changes in roster membership, role, map, control epoch, member location, or
  observed engagement invalidate obsolete follow routes. A currently confirmed
  transport passenger completes the shared safe passenger lifecycle rather than
  inventing an exit.
- Voluntary follow pauses for observed low personal health or low mana in a
  nearby living assigned healer. Unknown resources do not imply low resources.
- Existing observed engagement, threat establishment delay, live threat
  throttling and local healer triage remain in place. A healer preserves
  resources for an observed nearby living group tank rather than initiating
  discretionary damage. Direct self-defense and environmental recovery remain
  higher-priority safety work.

## Debugging

The local debug controller has typed emote, timed hold, sit/stand, and
destination-preserving replan requests. The hold is bounded and does not mask
survival or safe stationary healer support. `wowctl why <lane>` is read-only
and reports the last recorded scheduler wait category and snapshot freshness;
it is not a claim about an unobserved current server state. See [WOWCTL.md](WOWCTL.md).

Selected-member debug follow, coordinated invitations, group resurrection,
explicit shared dungeon/raid mechanics, and group-wide interrupt assignment
remain separate features. They need authoritative member and capability evidence
and must not bypass shared movement, permissions, or ordinary server rules.
