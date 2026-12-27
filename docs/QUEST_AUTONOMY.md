# Quest Intelligence and Autonomous Progression

The comparison baseline is `28b3b86`. See the
[capability matrix](QUEST_CAPABILITY_MATRIX.md) for verified boundaries of the
unchanged observation and command interface. Use the
[CLI guide](WOWCTL.md) for retained progress and candidate evidence.

## Recovery policy

- For an unanswered or rejected bot-owned NPC attempt, reuse the existing
  per-giver backoff. The watchdog can extend the third consecutive failure to
  the existing maximum deferral. An authoritative answer with no actionable
  offer ends the transport/response streak, not the quest's progress streak.
- Rejected bot loot, no-open timeouts, and unconfirmed closes share the
  existing 5-second and 20-second retry delays, with the exhausted corpse
  released for other work. A missing matching close never grants loot credit,
  never changes bag counts to a guessed value, and never authorizes reopening
  against an uncertain window. Ordinary non-loot work can proceed.
- Missing definitions yield to other quests while awaiting server data. A
  quest may be queried three times per mission/session, with 5 and 20 second
  waits between attempts; an observed definition releases the hold. When proven
  full bags prevent a safe sale, the existing missing-definition and
  item-template requests can be rechecked after a slower bounded five-minute
  interval, without treating repeated identical evidence as fresh. If nothing
  viable remains, the ordinary fallback giver scan runs no more often than
  every ten seconds and records a waiting reason between queries.
- After three terminal grounded path failures and the existing bounded route
  recovery checks, quest search, direct turn-in and giver discovery defer the
  failed destination. The shared waypoint history keeps the failure reason and
  region across new work IDs and survival interruptions. An unchanged failure
  can be checked again after 3, 6, 12 and at most 15 minutes. Ordinary failures
  retain their shorter delays. Different source hints and validated alternate
  approaches remain eligible; so does a live giver in the verified interaction
  range. Server-confirmed quest progress or a changed relevant inventory count
  clears the corresponding search evidence. A new mission or session resets
  the history. A retry deadline permits a new checked route, not unvalidated
  motion. This policy does not confirm quest progress or override survival,
  maintenance, group or manual control.
- Local movement predictions support operational navigation and revalidation,
  but cannot establish authoritative quest-facing confirmation, quest credit,
  inventory gains, or reward. Retained quest-facing work keeps the bounded
  timeout fallback and stricter en-route giver rule; genuine inbound heading
  evidence can wake it early. Local successful movement/facing can end an
  operational failure streak without granting confirmed progress. The watchdog
  does not change movement policy or preempt death/survival. See
  [facing and movement provenance](FACING_AND_MOVEMENT_DIAGNOSTICS.md#current-facing-and-movement-provenance).

- Proven full capacity is distinct from unavailable inventory capacity,
  money, or equipment-condition evidence. A missing observation invalidates
  its authority; unchanged values can be reported again when genuinely
  observed. Solo bag relief may approach an existing known seller hint,
  but only an observed matching live vendor can authorize the interaction.
  A missing or blocked vendor location is deferred; an alternate bounded
  candidate may be selected. Autonomous distant bag detours do not leave
  a group. Unsafe or unproven sales remain blocked.
- Stale negative turn-in evidence is not permanent. Meaningfully changed
  relevant quest, item or money evidence can retire it; a bounded re-probe
  at the actual nearby giver requires a fresh positive response before
  rewarding. An immediate in-range reward with a complete, validated
  item-free offer can proceed with full bags. An empty selectable list alone
  is not proof: guaranteed rewards and reward-spell ambiguity must also be
  excluded. Unknown or item-bearing offers retain capacity checks. An
  authoritative quest completion confirms the quest's terminal state; neither
  it nor the reward choice alone proves that a selected item entered inventory.
- A removed or respawned corpse retires its own bag-pressure sentinel, not
  an independent authoritative zero-slot observation. Delayed-only corpse
  retries yield to other eligible work; open owned loot keeps normal priority.
  Living combat arrival failures have their own target-specific deferral.
  A credited kill or observed death retires that living-only deferral, not
  a genuine corpse or general interaction deferral. A corpse or loot object,
  quest-giver and vendor retain their own existing checks. The final action
  validator still owns the applicable checks. This does not resolve a possible
  unsolicited loot-close response race before the expected transaction stage;
  loot credit still requires matching transaction evidence.
  Repeat-death grinding also requires the current character and appropriate
  quest/combat permissions; otherwise eligible quest work may resume.

## Grounded turn-in and loot approaches

A failed direct geometry approach does not delay a distinct validated
geometry flank. Geometry flank profiles are bounded and exhausted after
one pass; actual threat-related and direct interaction retry policies remain
separate. Directional failed approach history recognizes resampled forward
edges, but permits distinct transverse or reverse departures that pass the
normal history and safety checks. The stationary checked departure fallback
can select a short safe turn and useful onward route without changing the
quest objective.

During an owned static turn-in search, the worker can query missing status
for an eligible matching observed giver without interrupting the ongoing
route. A current authoritative reward status permits the existing grounded
same-quest handoff; the stop and approach must still pass their own ownership,
risk and range checks. Static hints are not live interaction authority.

Corpse approach and final loot validation use current three-dimensional
range. A recently fallen mover must have valid landing evidence before loot.
If the corpse position changes during approach, refresh the current target
and revalidate arrival instead of using the obsolete contact. A local route
endpoint, successful movement write or opened loot window is not proof that
items entered inventory.

## Voluntary combat continuity

After committing to a voluntary solo quest or field encounter, the engine
retains the exact living target across individual cast completion and global
cooldown. The target is scoped to the current character, world, mission,
owner and work. The next legal offensive action can continue that encounter;
a cast finish is not a kill and need not start another pull. Actual death,
ineligibility, explicit failure or loss of scope retires the engagement.
Observed health improvement renews the bounded no-progress check; the existing
30-second absence-of-progress bound prevents indefinite target retention.
This is not a new delay between spells. Survival and actual attackers,
manual control, group rules, legal action readiness and urgent maintenance
retain priority. Offline regressions exercise cast-cycle continuity, release
and death credit; live combat verification is pending.

### Own cast occupancy

A current observed own cast or channel occupies ordinary movement until its
observed end or exact outcome. A sent, current-scope known noninstant cast
can also occupy movement while awaiting its correlated response, under the
existing bounded 2.75-second response window. This is not confirmation of
a cast, an extra global-cooldown wait or a post-cast delay. Exact terminal
or failed response and expiry release the corresponding evidence; an
unrelated caster/spell observation cannot end the actual owned cast.

New ordinary route requests, existing ordinary route execution, immediate
movement/facing and the facing prerequisite all respect this occupancy.
A valid existing route remains available for revalidation and continuation
after the cast. Existing authorized recovery purposes (survival approach,
corpse run, escape and bounded defensive reposition), operator control and
STOP retain their existing authority and safety checks. The defensive
reposition path itself already rejects active player or threat casts,
requires a current qualifying attacker and revalidates risk and range; it
is not a general exemption for voluntary tactical movement. Manual takeover
continues to fence the bot. Live cast and trainer behavior require separate
verification; these are offline-tested changes.

## Server status before starter hints

A server-reported available quest from a visible giver on the same map and
floor is preferred over a static starter hint within the bounded discovery
range. The worker still walks into interaction range before opening the
giver. A reported unavailable status for the matching live spawn beats the
catalog hint; a different map or spawn cannot veto it. A known-unavailable
giver or a starter whose quest is already in the journal or completed is
not pursued for acquisition. A matching status change while approaching
cancels the walk instead of opening the giver.

Unseen givers and unknown status remain search leads, not confirmed offers.
The fallback still requests server status and can choose a mapped hub when
there is no actionable local evidence.

## Empty journal hub search

When the empty-journal fallback is allowed, the worker can look for a nearby group of quest givers. This is separate from the search for a specific active objective.

1. [Static hints](../crates/wow-policy/src/questing/static_hints.rs) search the same map within 800 yards. A candidate must be more than 75 yards away and have at least three distinct creature giver entries within 75 yards of it.
2. The [lane engine](../crates/wow-engine/src/lane/engine.rs) checks movement permission and the current movement state. A qualifying combat encounter can interrupt travel. The worker can then resume the same goal.
3. The worker records up to 16 checked hubs. Points within 75 yards on the same map count as the same hub. After a hub search ends, the worker waits at least 60 seconds before another hub attempt. Mission replacement and death clear the current approach, not the checked-hub list or cooldown. A session reset clears both.

After the local quest-status check, a viable unchecked hub takes priority
over an optional local pull or a field trip. An empty journal is not evidence
of a level requirement. If no hub route is available, the existing bounded
field fallback uses currently observed level-appropriate targets, not a
guess about why a quest was unavailable. The bot still reevaluates newly
observed quest evidence. It budgets three speculative starter or hub trips
during an empty-journal search. Once spent, it continues querying nearby
givers but stops routing to unconfirmed hints and tries the field fallback
when safe. An observed new quest, a level gain, or a new world session
renews the budget, not the passage of time. Checked hubs are not re-entered
merely because the player happens to be within their radius.

A cluster is a search hint. Arrival does not establish that an NPC offers an eligible quest. Check [quest evidence](WOWCTL.md) for a live offer and a matching journal change. These rules do not establish quest-chain prerequisites or generic exploration credit.

## Search and ranking audit

The local `e970ee4` backup and later `3f1c6bc` reference both include
`next_search_roam_destination`: an eight-direction 25-yard ring around an
origin, used when authored hints were exhausted. The original `d01d0de`
quest work checked grounded collection and turn-ins before free roam. The
current `engine/local_search.rs` implementation already retains the useful
pattern and adds a stable trusted/reached origin, visited and rejected
candidates, a bounded optional outer ring, and current threat/path checks.
Importing the old fallback would restore unverified wandering rather than
fix a demonstrated lost capability.

Current routing deliberately separates nearby verified hand-ins, shared
sources, focused work, grounded hints, and unverified/exhausted work. New
authoritative objective or item progress clears the corresponding history;
a changed world/session resets transient search. Death cancels the owned
route and pending interaction rather than treating a failed trip as a new
unvisited goal. No travel-to-unknown rule or universal scoring formula was
added.

The stock catalog contains possible chain-related fields, but the current
quest definition does not carry general verified prerequisites or chain
edges. A new journal entry matching an accept request is acceptance evidence;
an observed offer at the same giver after a reward is reported separately,
not inferred to be a chain link. Missing old fields stay unknown.
