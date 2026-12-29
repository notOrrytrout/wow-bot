# First legacy proxy port

Code: `d76cf53`, based on `5ef9876`. The action validator, configured-session ownership fence and existing gameplay serializers are reused. The scope is four specific gameplay actions and a safe hold for unsupported generic gathering; no raw dispatch, authentication, server or live-realm changes.

| Audit | Port | Boundary |
|---:|---|---|
| 2 | Use the server-selected self-resurrection option once before spirit release. If the character remains dead, use the existing release flow after three seconds. | Requires a safe, dead, unreleased character with a current server option. Does not accept another player's resurrection. |
| 10 | Issue the stock pet-follow command after confirmed escape movement when the controlled pet is fighting the only observed attacker, away from the owner. | Does not cancel observed player defense or change pet reaction/autocast. |
| 30 | Hold at a visible unsupported resource node instead of repeatedly queueing an unencodable Gather command. | Mining and herbalism need a dedicated verified lock interaction. Generic object use is not equivalent. |
| 31 | Cast known Fishing with an already-equipped pole and use one new, ready, owned bobber from that cast. The existing loot flow requires a matching response. | No automatic pole equipping or redirected fishing-hole loot. |
| 52 | Navigate to the verified Frostmane Hold area and submit trigger 169 after five server-confirmed kills. | Only Quest 287 is covered. Turn-in still requires server-confirmed completion. |

The relevant stock server behavior is scoped by the self-resurrection, pet-action and area-trigger handlers, and by the GameObject fishing versus OpenLock paths. The Rust code does not infer death options, bobber ownership or quest credit from a name, timer or command acknowledgment.

## Offline verification

- Locked workspace tests: **750 passed**, 0 failed. The 3 tests requiring local map assets were run separately and all passed.
- Format, locked workspace/all-targets check, Clippy, and worker/supervisor/CLI builds passed. The retired specification validation also passed at that revision; its original record remains in Git history. Clippy emitted warnings on unchanged lines.
- Test4 was not started or contacted. This does not validate end-to-end timing, catch/loot behavior or quest credit on a live realm.

See the [restoration matrix](RESTORATION_MATRIX.json) for fixture names and failing baseline runs. Shared threat/group interrupts and persistent reconnect memory were not changed by this batch.
