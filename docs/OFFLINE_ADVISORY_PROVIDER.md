# Offline advisory review boundary

`wow_infra::llm::advisory` is an isolated, caller-driven boundary for **neutral
human review of validation summaries**. It is not a task scheduler, application
controller, agent loop, or source of executable actions. No runtime or live
provider is wired to it. Its tests do not establish live model-provider parity.

## Input and output contract

- The typed input contains four aggregate counts: passed, failed, skipped, and
  pending; at most 10,000 checks in total. It has no arbitrary text, paths,
  identifiers, credentials, state snapshots, or logs. The generation is retained
  locally and is not included in the serialized context.
- The shared JSON context policy and provider byte/UTF-8 checks constrain the
  serialized input and response before interpretation. The shared default bounds
  (32 KiB context, 64 KiB response, 15 seconds) are hard upper limits here;
  callers may request stricter positive limits. The mock returns already-owned
  bytes; this does not limit allocation inside an arbitrary external provider.
- The only accepted response shape is `{ "focus": "summary" }`, or the same
  shape with `"failures"` or `"incomplete_evidence"`. A focus inconsistent with
  the aggregate counts, an unknown field, or malformed text is not accepted.
  No free-text response, commands, or executable instructions are returned.
- A missing provider, invalid response, provider error or provider timeout
  selects a deterministic human-review focus: failures first, then incomplete/no evidence, otherwise summary. This
  does not turn a check into a pass or establish acceptance.

## Lifetime and stale-result boundary

The caller owns a monotonically advancing generation and a validity channel.
A generation must never be reused, and its cancellation is permanent. An
already-cancelled, obsolete, or closed-owner request is rejected; so is one
invalidated while its cooperative provider future is pending or becoming
ready. Those outcomes return no fallback because even deterministic advice is
obsolete. The caller must also recheck a returned result's generation and
cancellation at display time.

The provider request has a bounded operation timeout. This is not a
gameplay task retry delay. Timeout, cancellation, replacement or owner
closure drops the cooperative provider future. This cannot preempt a
blocking poll or stop work spawned elsewhere. The boundary does not spawn
tasks or supply an external provider adapter. Provider errors become fixed
reason labels, not raw response or error content.

## Synthetic validation

The inline tests use fixed aggregate counts, mock JSON bytes, a pending future,
and synthetic generation/cancellation changes. They cover the allowlisted
context, deterministic fallback, invalid or oversized input and output,
provider timeout, stale responses and closed owners. They do not run the application, connect
to hosting services, or establish production provider or application readiness.

After integrating the source, the focused library test filter is:

```sh
cargo test --locked --offline -p wow-infra --lib llm::advisory::tests
```
