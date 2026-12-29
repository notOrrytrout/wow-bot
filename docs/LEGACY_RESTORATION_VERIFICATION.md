# Legacy restoration verification

## Integration scope

The verified subset was applied to local main. Unresolved entries remain in the [machine-readable matrix](RESTORATION_MATRIX.json); this is not a claim that all planned behavior was recovered.

- Starting revision: `49c2dc231059f8f743d87a02d62c9fede908f8b4`.
- Implementation commits: `247df02` (bounded search and runtime safeguards) and `e10c31b` (grounded hunter lessons, shared pull safety, and trusted-hint diagnostics).
- Proxy tree retained: `50b91bb211e59de04682513750f50b4d8314cf47`.
- Rust verification used pinned dependencies and offline cargo mode. Tests ran headless as explicitly authorized, after macOS Accessibility preflight failed. No Terminal windows were created.
- Realm: not run. No local authserver/worldserver processes were found; no service was started, credentials accessed, or game session opened.

## Offline results

| Check | Result | Evidence |
|---|---|---|
| Integrated workspace | Passed: 703 passed, 0 failed, 2 map fixtures reported separately | `manager-verified-workspace-adf0e8c8` |
| Offline navigation maps/MMAPs | Passed: 2 passed, 0 failed | `manager-verified-maps-d142dd6d` |
| World knowledge and Python tools | Passed: 43 passed | `manager-verified-tools-8c3a6906` |
| Format | Passed | `manager-verified-format-e43f80df` |
| Locked workspace check | Passed | `manager-verified-check-659d5980` |
| Clippy | Passed | `manager-verified-clippy-5780badb` |
| Worker, supervisor, wowctl build | Passed | `manager-verified-build-0383dce4` |
| Retired specification validation (historical only) | Passed | Original receipt in Git revision `4683bb9` |

The first sandboxed baseline failed when supervisor tests bound synthetic Unix sockets. Local IPC verification outside that sandbox passed without opening any realm connection. The two fixture-gated navigation tests passed separately against local test data.
Clippy is not warning-free. Existing warnings were retained; the new manual range check warning in the first combined build was corrected.

## Confirmed red → green examples

- Route suitability: routes with identical endpoints but different segment exposure. Optional pulls are rechecked on resume and cannot suppress direct defense.
- Gathering search: time expiration does not resurrect an unchanged exhausted sweep.
- Scripted item use: the nearer awake peon does not win over an observed sleeping target; the three bounded hunter lessons wait for authoritative completion.
- Group follower: the dead leader and wrong-distance fallback no longer win.
- CLI: missing commands, stale/wrong-run handling, and session-only memory.
- Trainer detour: two validated legs, bounded walking estimate, no ungrounded reverse route.

## Remaining constraints

- Proxy-dependent operations were not emulated. Quest 287 still lacks an existing confirmed area-trigger execution path.
- Session diagnostics do not implement persistent or shared memory. Raid reset and exact material goals require new authoritative state or typed goal input.
- Source discovery indexed the archived snapshots and compared selected historical behaviors; it does not claim line-by-line equivalence across every archive.
- The protected Documents checkout is a discovery source, not an integration target.
