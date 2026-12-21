# Repair action reliability and measure diagnostic overhead

## Why

A Test4 capture showed paired NPC interaction and facing delays. The release
capture consumed more CPU than the two runtime processes combined in that
particular capture. Asset, navigation cadence, realm and proxy changes would
not address those observations directly.

## Scope

Separate action preparation, dispatch, and authoritative completion; add
independent local operator receipts and bounded loot-close recovery. Improve
capture behavior without changing its retained event budget or redaction.
Measure adapter projection in release fixtures before considering optimization.
Realm, proxy and server configurations remain unchanged.
