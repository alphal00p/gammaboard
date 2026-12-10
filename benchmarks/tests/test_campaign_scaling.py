"""The campaign fixture's records and reports, without a database."""

import datetime as dt
import json
from pathlib import Path
import tempfile
import unittest

from benchmarks.campaign_scaling import (
    RESOURCES,
    child_records,
    markdown,
    private,
    refreshes,
    summary,
)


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


def requests(total=1000, active=2, repeats=3, refreshed=None):
    """requests.jsonl rows of one case, timed so medians are predictable."""
    rows = []
    for phase in ["cold", "warm", "changed"]:
        for repeat in range(1 if phase == "cold" else repeats):
            for index, resource in enumerate(RESOURCES):
                row = dict(
                    arm="current",
                    phase=phase,
                    total=total,
                    active=active,
                    repeat=repeat,
                    resource=resource,
                    seconds=(index + 1) * (repeat + 1) / 1000,
                )
                if resource != "controller":
                    row.update(
                        bytes=6000 if resource.startswith("overview") else 1_000_000,
                        refreshed_children=(refreshed or {}).get(
                            phase, dict(cold=total, warm=0, changed=active)[phase]
                        ),
                    )
                rows.append(row)
    return rows


class CampaignReportTests(unittest.TestCase):
    def test_diagnostics_must_refresh_exactly_the_changed_children(self):
        self.assertEqual(refreshes(requests()), [])
        errors = refreshes(requests(refreshed=dict(warm=1000)))
        self.assertEqual(len(errors), 3)
        self.assertIn("warm", errors[0])

    def test_summary_takes_medians_and_markdown_has_one_table_per_case(self):
        with tempfile.TemporaryDirectory() as directory:
            http = Path(directory)
            rows = requests() + requests(active=8)
            (http / "requests.jsonl").write_text(
                "".join(json.dumps(r) + "\n" for r in rows)
            )
            table = summary(http)
            self.assertTrue((http / "summary.csv").exists())
        self.assertEqual(len(table), 2 * len(RESOURCES))
        controller = table[0]
        self.assertEqual(controller["resource"], "controller")
        self.assertAlmostEqual(controller["cold_ms"], 1.0)
        self.assertAlmostEqual(controller["warm_ms"], 2.0)  # median of 1, 2, 3 ms
        text = markdown(table, dict(children=2000, seconds=768), 3)
        self.assertEqual(text.count("| Resource |"), 2)
        self.assertIn("1,000 children, 8 active", text)
        self.assertIn("| Controller tick | 1.0 | 2.0 | 2.0 | — |", text)
        self.assertIn("| 2.0 / 3.0 / 4.0 | 4.0 / 6.0 / 8.0 |", text)
        self.assertIn("| 6 kB |", text)
        self.assertIn("| Child catalog | 8.0 | 16 | 16 | 1.0 MB |", text)
        self.assertIn("took 12.8 min", text)


if __name__ == "__main__":
    unittest.main()
