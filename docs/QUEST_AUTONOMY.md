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
  waits between attempts; an observed definition releases the hold. If nothing
  viable remains, the ordinary fallback giver scan runs no more often than
  every ten seconds and records a waiting reason between queries.
- Movement, facing, and inventory updates still rely on their existing
  authorities. The generic watchdog does not change movement, treat a facing
  fallback as objective progress, or preempt death/survival.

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
