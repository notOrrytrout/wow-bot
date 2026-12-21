# Prioritize opportunistic quest turn-ins and trace facing separately

## Why

The saved 27b9751 run reached a quest 3096 static turn-in hint but did not
record a reward interaction. The 220bb3f run completed quest 380 and chose
quest 3901, whose objective hint was closer than either completed quest's
turn-in hint. A completion flag alone is not a reason to abandon useful work.

An independent combat trace contains repeated equivalent facing requests.
Make the proposed action lifecycle observable, preserve the current bounded
facing fallback, and keep safety/recovery ahead of ordinary quest work.
