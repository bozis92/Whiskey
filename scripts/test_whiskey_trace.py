"""Offline regression cases for whiskey-trace.py, no GPU required."""
import runpy
from pathlib import Path
import unittest

audit = runpy.run_path(str(Path(__file__).with_name("whiskey-trace.py")))


def action(family, index, start, end):
    return family, index, {
        "time_range": {"start_ns": start, "end_ns": end}, "type": "dispatch"
    }


class TraceTest(unittest.TestCase):
    def test_union(self):
        union = audit["coverage"]
        self.assertEqual(union([]), 0)
        self.assertEqual(union([(5, 7), (1, 6), (2, 3), (7, 8), (20, 20), (9, 8)]), 7)

    def test_queue_overlap_and_frame_clipping(self):
        frame = {"frame_index": 0, "time_range": {"start_ns": 10, "end_ns": 20}}
        actions = [
            action("graphics", 0, 8, 16), action("graphics", 0, 14, 17),
            action("compute", 1, 12, 18), action("compute", 2, 14, 15),
            action("transfer", 3, 19, 23), action("transfer", 3, 20, 24),
        ]
        r = audit["analyze_frame"](frame, actions)
        self.assertEqual(r["action_starts"]["dispatch"], 4)
        self.assertEqual(r["queue_action_ns"]["0-graphics"], 7)
        self.assertEqual(r["graphics_compute_overlap_ns"], 5)
        self.assertEqual(r["any_action_ns"], 9)
        self.assertEqual(r["unattributed_ns"], 1)

    def test_partial_page(self):
        class Fake:
            def call(self, _, offset, limit):
                return {"offset": offset, "total": 5, "records": list(range(offset, min(offset + 2, 5)))}
        self.assertEqual(list(audit["Trace"].rows(Fake(), "test")), list(range(5)))

    def test_rank_samples_without_instruction_data(self):
        class Fake:
            def rows(self, _, query):
                if query == "stall_reason_types":
                    return [{"type_index": 4, "name": "Long Scoreboard"}]
                return [{"shader_index": i, "shader_module_hash": str(i)} for i in range(4)]

            def call(self, _, shader_index, **kwargs):
                return {"available": shader_index != 3, "performance": {
                    "sample_count": shader_index, "sass_counters": {"available": False},
                    "stall_reasons": [{"type_index": 4}, {"type_index": 100}]}}
        ranked = audit["shader_samples"](Fake(), {}, 1)
        self.assertEqual(len(ranked), 1)
        self.assertEqual(ranked[0]["module"], "2")
        self.assertEqual(ranked[0]["stalls"][0]["name"], "Long Scoreboard")
        self.assertIsNone(ranked[0]["stalls"][1]["name"])
        self.assertIsNone(ranked[0]["sass"])

    def test_bindings_must_be_inside_one_marker(self):
        def span(a, b, **kwargs):
            return dict(time_range=dict(start_ns=a, end_ns=b), **kwargs)
        bind = audit["marker_bindings"]
        tag = "phase | compute 0123456789abcdef"
        marks = [span(2, 10, name=tag), span(10, 20, name="draws 3840x2160")]
        pipelines = [span(a, b, pipeline_index=i) for i, (a, b) in
                     enumerate([(0, 5), (2, 10), (5, 12), (6, 6), (10, 19)])]
        self.assertEqual(list(bind(marks, pipelines)), [(1, "0123456789abcdef")])
        self.assertFalse(list(bind(marks + [span(4, 8, name=tag)], pipelines)))

    def test_stalled_page(self):
        class Fake:
            def call(self, _, offset, limit):
                return {"offset": 0, "total": 5, "records": []}
        with self.assertRaises(ValueError):
            list(audit["Trace"].rows(Fake(), "test"))


if __name__ == "__main__":
    unittest.main()
