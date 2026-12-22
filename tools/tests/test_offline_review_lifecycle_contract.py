"""Synthetic trace-oracle fixtures for local offline validation infrastructure.

This is a test-only contract oracle, not an executor or scheduler. It does not
import, launch, control, or communicate with the application.
"""
from dataclasses import dataclass
import unittest


class ContractError(ValueError):
    """Synthetic trace contradicts the offline lifecycle contract."""


@dataclass(frozen=True)
class Event:
    sequence: int
    tick: int
    kind: str
    check_id: str | None = None
    generation: int | None = None


@dataclass(frozen=True)
class Check:
    generation: int
    state: str


TERMINAL = frozenset({"passed", "failed", "cancelled", "not-run"})


def review_trace(events):
    """Validate a fully specified trace with explicit generations and time.

    The function observes events only. It does not select work, retry, or
    generate actions. A rejected trace is evidence of a contract mismatch in
    the fixture, not evidence of application behavior.
    """
    checks = {}
    stopped = False
    previous_sequence = -1
    previous_tick = -1

    def require(condition, message):
        if not condition:
            raise ContractError(message)

    for event in events:
        require(type(event.sequence) is int and event.sequence > previous_sequence,
                "sequence must increase")
        require(type(event.tick) is int and event.tick >= 0 and event.tick >= previous_tick,
                "monotonic tick cannot move backward")
        previous_sequence, previous_tick = event.sequence, event.tick
        if event.kind == "stop":
            require(not stopped and event.check_id is None and event.generation is None,
                    "duplicate or malformed whole-review stop")
            stopped = True
            continue
        require(isinstance(event.check_id, str) and bool(event.check_id), "check identity required")
        require(type(event.generation) is int and event.generation >= 0, "generation required")
        current = checks.get(event.check_id)
        if event.kind == "register":
            require(not stopped, "registration after whole-review stop")
            require(current is None or (current.state in TERMINAL and
                                        event.generation > current.generation),
                    "new generation may not overwrite unfinished or newer work")
            checks[event.check_id] = Check(event.generation, "pending")
            continue
        require(current is not None, "event for unknown check")
        if event.kind == "stale-discarded":
            # A delayed result is recorded as discarded; it cannot alter the
            # current check. This is explicit observability, not silent success.
            require(event.generation < current.generation, "stale-discarded requires older generation")
            continue
        require(event.generation == current.generation, "stale or future generation cannot mutate state")
        if event.kind == "start":
            require(not stopped and current.state == "pending", "invalid start")
            next_state = "running"
        elif event.kind == "cancel-request":
            require(current.state == "running", "cancel request needs running check")
            next_state = "cancelling"
        elif event.kind in {"passed", "failed"}:
            require(current.state == "running", "result requires running check")
            next_state = event.kind
        elif event.kind == "cancelled":
            require(current.state == "cancelling", "cancellation acknowledgement requires request")
            next_state = "cancelled"
        elif event.kind == "not-run":
            require(current.state == "pending", "not-run requires untouched pending check")
            next_state = "not-run"
        else:
            raise ContractError("unknown lifecycle event")
        checks[event.check_id] = Check(current.generation, next_state)
    require(not stopped or all(check.state in TERMINAL for check in checks.values()),
            "stopped review must account for every registered check")
    return stopped, checks


def trace(*rows):
    """Explicit ordering for fixed synthetic monotonic-time fixtures."""
    return [Event(index, *row) for index, row in enumerate(rows)]


class OfflineReviewLifecycleContractTests(unittest.TestCase):
    def test_failure_is_local_and_does_not_report_independent_work_as_finished(self):
        stopped, checks = review_trace(trace(
            (0, "register", "format-check", 1),
            (0, "register", "data-schema-check", 1),
            (1, "start", "format-check", 1),
            (2, "failed", "format-check", 1),
        ))
        self.assertFalse(stopped)
        self.assertEqual(Check(1, "failed"), checks["format-check"])
        self.assertEqual(Check(1, "pending"), checks["data-schema-check"])

    def test_explicit_cancellation_is_distinct_from_failure_and_pass(self):
        stopped, checks = review_trace(trace(
            (0, "register", "documentation-check", 1),
            (1, "start", "documentation-check", 1),
            (2, "cancel-request", "documentation-check", 1),
            (2, "cancelled", "documentation-check", 1),
        ))
        self.assertFalse(stopped)
        self.assertEqual(Check(1, "cancelled"), checks["documentation-check"])

    def test_cancel_request_is_not_completion(self):
        _, checks = review_trace(trace(
            (0, "register", "format-check", 1),
            (1, "start", "format-check", 1),
            (2, "cancel-request", "format-check", 1),
        ))
        self.assertEqual(Check(1, "cancelling"), checks["format-check"])

    def test_stop_accounts_for_running_and_pending_checks_explicitly(self):
        stopped, checks = review_trace(trace(
            (0, "register", "format-check", 1),
            (0, "register", "schema-check", 1),
            (1, "start", "format-check", 1),
            (2, "stop", None, None),
            (2, "cancel-request", "format-check", 1),
            (3, "cancelled", "format-check", 1),
            (3, "not-run", "schema-check", 1),
        ))
        self.assertTrue(stopped)
        self.assertEqual(Check(1, "cancelled"), checks["format-check"])
        self.assertEqual(Check(1, "not-run"), checks["schema-check"])

    def test_stop_cannot_be_reported_while_outcomes_are_missing(self):
        with self.assertRaisesRegex(ContractError, "account for every"):
            review_trace(trace((0, "register", "format-check", 1),
                               (1, "stop", None, None)))

    def test_stop_forbids_new_starts_and_registrations(self):
        for event in ((2, "start", "format-check", 1),
                      (2, "register", "other-check", 1)):
            with self.subTest(event=event), self.assertRaises(ContractError):
                review_trace(trace((0, "register", "format-check", 1),
                                   (1, "stop", None, None), event))

    def test_late_result_cannot_mutate_newer_generation(self):
        _, checks = review_trace(trace(
            (0, "register", "format-check", 1),
            (0, "start", "format-check", 1),
            (1, "failed", "format-check", 1),
            (2, "register", "format-check", 2),
            (2, "stale-discarded", "format-check", 1),
        ))
        self.assertEqual(Check(2, "pending"), checks["format-check"])
        with self.assertRaisesRegex(ContractError, "generation cannot mutate"):
            review_trace(trace((0, "register", "format-check", 1),
                               (1, "start", "format-check", 1),
                               (2, "failed", "format-check", 1),
                               (3, "register", "format-check", 2),
                               (4, "passed", "format-check", 1)))

    def test_same_tick_order_explicit_and_regressing_time_rejected(self):
        with self.assertRaisesRegex(ContractError, "cannot move backward"):
            review_trace(trace((10, "register", "format-check", 1),
                               (9, "start", "format-check", 1)))
        with self.assertRaisesRegex(ContractError, "sequence must increase"):
            review_trace([Event(1, 0, "register", "format-check", 1),
                          Event(1, 0, "start", "format-check", 1)])
        _, checks = review_trace(trace((10, "register", "format-check", 1),
                                       (10, "start", "format-check", 1),
                                       (10, "passed", "format-check", 1)))
        self.assertEqual(Check(1, "passed"), checks["format-check"])

    def test_duplicate_terminal_result_cannot_change_recorded_outcome(self):
        with self.assertRaisesRegex(ContractError, "result requires running"):
            review_trace(trace((0, "register", "format-check", 1),
                               (1, "start", "format-check", 1),
                               (2, "failed", "format-check", 1),
                               (3, "passed", "format-check", 1)))


if __name__ == "__main__":
    unittest.main()
