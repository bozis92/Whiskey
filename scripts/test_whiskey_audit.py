"""Offline regression tests for the full-run report."""
import runpy
import unittest
from pathlib import Path

audit = runpy.run_path(str(Path(__file__).with_name("whiskey-audit.py")))["audit"]


class AuditTests(unittest.TestCase):
    def test_distinguish_indirect_drops_and_pipeline_rejections(self):
        result = audit([
            "card memory summary card_mb=900 budget_mb=1000 refused=0 pipelines=3300",
            "host mesh pipeline: refused error=0x80070057",
            "dropped per frame: 0 without a host pipeline (0 being made), 2 indirect executions",
        ])
        self.assertEqual(result["flagged_lines"], {"pipeline refusal": 1, "indirect drops": 1})
        self.assertEqual(result["min_logged_headroom_mib"], 100)

    def test_binding_counts_and_graph_activity(self):
        result = audit([
            "recorded DispatchGraph shader=34fb51b8a0312e82 indirect=false",
            "uav_null=0.0 (null_slot=0.0 live_mismatch=0.0) srv_live_mismatch=5.1",
        ])
        self.assertEqual(result["flagged_lines"], {"srv_live_mismatch": 1})
        self.assertEqual(result["graph_shaders"], ["34fb51b8a0312e82"])

    def test_null_details_do_not_hide_failures(self):
        result = audit([
            "uav_null=7.0 (null_slot=6.0 live_mismatch=0.0) srv_live_mismatch=2.0 uav_no_view=1.00 srv_typed_raw=2.0",
            "uav_null=1.0 srv_live_mismatch=0.0 uav_no_view=0.00",
        ])
        self.assertEqual(result["peak_bindings_per_frame"]["uav_no_view"], 1.0)
        self.assertEqual(result["peak_bindings_per_frame"]["srv_typed_raw"], 2.0)
        self.assertEqual(result["flagged_lines"]["missing binding field live_mismatch"], 1)
        self.assertEqual(result["flagged_lines"]["uav_null"], 2)

    def test_hitch_fields_preserve_unknown_and_zero_waits(self):
        result = audit([
            "08:33:13 hitch: frame interval exceeded threshold dt_ms=101.5 thin_wait_ms=71.0",
            "08:33:14 hitch: frame interval exceeded threshold dt_ms=158.5 draws=7112 pso_wait_ms=0.0",
        ])
        self.assertEqual(result["hitch_reports"], 2)
        worst = result["longest_intervals"][0]
        self.assertEqual(worst["pso_wait_ms"], 0.0)
        self.assertEqual(worst["draws"], 7112)
        self.assertNotIn("thin_wait_ms", worst)

    def test_parallel_waiters_and_fg_totals(self):
        result = audit([
            f"stall on draw/dispatch ms={ms} frame=123 shaders=[mesh 01, pixel 02]"
            for ms in [2113, 2069]
        ] + [
            "DLSS frame generation: running focused=false observed_presents=12 observed_extra=0",
            "DLSS frame generation: running focused=true observed_presents=99 observed_extra=97",
        ])
        self.assertEqual(result["pipeline_waits_ms_frame_stages"], [(2113, "123", "mesh 01, pixel 02")])
        self.assertEqual((result["fg_observations"], result["fg_extra"]), (111, 97))


if __name__ == "__main__":
    unittest.main()
