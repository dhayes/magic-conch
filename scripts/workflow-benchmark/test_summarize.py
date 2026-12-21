import unittest

from summarize import attribute_stages, recovery_timing


def call(tool, start_ms, end_ms):
    return {"tool": tool, "start_ns": start_ms * 1_000_000, "end_ns": end_ms * 1_000_000}


def stage(request, label, start_ms, end_ms):
    return {"request": request, "label": label, "end_us": end_ms * 1000,
            "duration_us": (end_ms - start_ms) * 1000}


class RecoveryTimingTests(unittest.TestCase):
    def test_attribution_partitions_requests_without_counting_overlaps_twice(self):
        outer = call("long_call", 10, 100)
        inner = call("nested_call", 40, 80)
        known = [stage(1, "request", 20, 90), stage(1, "child", 50, 60)]
        ambiguous = stage(2, "unknown owner", 50, 70)
        outside = stage(3, "partly outside", 0, 15)
        for rows in ([outer, inner], [inner, outer]):
            by_call, unassigned = attribute_stages(rows, [*known, ambiguous, outside])
            self.assertEqual(by_call[rows.index(outer)], known)
            self.assertEqual(by_call[rows.index(inner)], [])
            self.assertEqual(unassigned, [ambiguous, outside])

    def test_overlapping_calls_and_handoff_intervals(self):
        rows = [call("screenshot", 100, 230), call("wait_for_control", 210, 600),
                call("wait_for_control", 220, 550), call("inspect_window", 800, 900)]
        spans = [stage(2, "local control handoff wait", 250, 580),
                 stage(3, "local control handoff wait", 230, 475)]
        self.assertEqual(recovery_timing(rows, spans),
                         {"call_seconds": 0.6, "between_calls_seconds": 0.2,
                          "handoff_wait_seconds": 0.35})

    def test_ready_missing_and_unrelated_traces(self):
        rows = [call("wait_for_control", 100, 120)]
        ready = stage(4, "control already available", 105, 105)
        self.assertEqual(recovery_timing(rows, [ready])["handoff_wait_seconds"], 0)
        unrelated = stage(3, "local control handoff wait", 50, 90)
        self.assertIsNone(recovery_timing(rows, [unrelated])["handoff_wait_seconds"])
        self.assertIsNone(recovery_timing(rows + [call("wait_for_control", 200, 220)],
                                          [ready])["handoff_wait_seconds"])

    def test_no_calls(self):
        self.assertEqual(recovery_timing([], []),
                         {"call_seconds": 0, "between_calls_seconds": 0, "handoff_wait_seconds": 0})

    def test_trace_must_fit_and_match_each_wait_call(self):
        rows = [call("wait_for_control", 100, 200), call("wait_for_control", 110, 150)]
        wait = stage(2, "local control handoff wait", 120, 180)
        outside = stage(3, "local control handoff wait", 90, 130)
        same_call = stage(3, "control already available", 160, 160)
        self.assertIsNone(recovery_timing(rows, [wait, outside])["handoff_wait_seconds"])
        self.assertIsNone(recovery_timing(rows, [wait, same_call])["handoff_wait_seconds"])


if __name__ == "__main__":
    unittest.main()
