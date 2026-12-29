# Legacy gameplay follow-up

Compared the legacy scheduler at `d01d0de` and kept the current priority loop. See [the comparison](LEGACY_PRIORITY_LOOP.md) for the orders, timing limitations, and targeted recovery change.

| Area | Integrated behavior | Boundary |
|---|---|---|
| Shared threat | Uses current server-observed group roster/threat. Non-tanks can hold discretionary damage near a living, explicitly assigned tank’s threat. | No guessed tank, speculative taunt, or cross-worker decision claims. |
| Group interrupts | Uses a confirmed member and a currently observed hostile NPC cast. At most one attempt per cast by this worker. | No cross-worker interrupt assignment or claim that a cast was interruptible or actually stopped. |
| Reconnect memory | Keeps current death-risk entries for the same character in the same worker, with existing five-minute expiration and location bounds. The existing forget control clears them. | No database write for the new cache or persistence across worker restart. `wowctl memory inspect` provides scope and count only. |
| Mining and herbalism | Uses the verified catalog, node readiness and a known profession spell. Mining requires an observed stock Mining Pick. Loot must match the authorized node. An unverified resource still produces a hold. | Does not assume a generic object click gathers. Fishing-pool support and other mining tools are not inferred. |
| Local debug sender | Adds single Fishing cast and calm owned-pet recall to the private, opt-in typed operator interface. Also uses the stock Fishing cast opcode. | Fish reports cast result, not a catch. Pet follow reports queue acceptance by the proxy, not observed pet movement. |
| Mountain steps | Terrain-only steps now respect their full 3D budget after sampling the actual floor. Floor-discontinuity evidence identifies the local rejection. | Existing routed paths and discontinuity thresholds are not relaxed. This does not identify the reported server error. |
| GM summon / server relocation | The server owns the move. On transfer notice the proxy holds all bot gameplay, invalidates queued old-world work, then resumes after the normal authoritative arrival and acknowledgement. A same-map correction fences old work before the normal acknowledgement. | No client-originated teleport, no early stop guarantee before the server starts the summon, and no resuming from a stale or missing acknowledgement. |

Code: `da0ab65`.

Locked workspace tests: **773 passed**, 0 failed; the 3 local map fixtures
were run separately and all passed. Formatting, Clippy, and
worker/supervisor/CLI builds passed. The retired specification validation
also passed at that revision; its original record remains in Git history.
Clippy emitted warnings on unchanged lines. Test4 was not started and no realm was contacted.
