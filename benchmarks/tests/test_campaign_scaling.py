"""The campaign fixture's records, without a database."""

import datetime as dt
import json
import unittest

from benchmarks.campaign_scaling import child_records, private


def prototype():
    metrics = {"busy": {}, "report_sequence": 0, "task_id": None}
    outputs = [dict(samples=32 * (i + 1), raw={"kind": "gammaloop"}) for i in range(4)]
    return dict(
        outputs=outputs,
        evaluator={"kind": "unit"},
        evaluator_metrics=dict(metrics, cumulative={}),
        sampler_metrics=dict(metrics),
    )


class CampaignFixtureTests(unittest.TestCase):
    def test_reports_form_valid_streams_and_finished_children_stop_earlier(self):
        end = dt.datetime(2026, 1, 1, tzinfo=dt.timezone.utc)
        live = child_records(prototype(), 7, 70, True, end)
        done = child_records(prototype(), 8, 80, False, end)
        self.assertEqual([r["kind"] for r in live].count("stage"), 0)
        self.assertEqual([r["kind"] for r in done].count("stage"), 1)
        for records, finish in [(live, end), (done, end - dt.timedelta(hours=1))]:
            reports = [r for r in records if r["kind"] == "report"]
            self.assertEqual(len(reports), 4)
            for role in ["evaluator", "sampler_aggregator"]:
                stream = [r for r in reports if r["role"] == role]
                times = [dt.datetime.fromisoformat(r["at"]) for r in stream]
                self.assertEqual(times[-1], finish)
                self.assertLess(times[0], times[1])
                first, last = (r["metrics"] for r in stream)
                self.assertEqual(
                    [first["report_sequence"], last["report_sequence"]], [1, 2]
                )
                self.assertEqual(first["epoch_started_at"], last["epoch_started_at"])
                self.assertEqual(last["node_uuid"], stream[0]["worker"])
                self.assertIsInstance(last["task_id"], str)
                for key in ["elapsed_seconds", "compute_seconds", "io_seconds"]:
                    self.assertLess(first["busy"][key], last["busy"][key])
                self.assertEqual(len(last["database_traffic"]["categories"]), 5)
        json.dumps(live + done)

    def test_fixture_writes_require_a_private_loopback_database(self):
        private("postgresql://postgres@127.0.0.1:5543/dashboard_bench_smoke")
        for address in [
            "postgresql://remote/dashboard_bench_smoke",
            "postgresql://127.0.0.1/production",
            "postgresql:///dashboard_bench_smoke",
        ]:
            with self.assertRaises(ValueError):
                private(address)


if __name__ == "__main__":
    unittest.main()
