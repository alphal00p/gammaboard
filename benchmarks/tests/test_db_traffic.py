"""Traffic harness layout and analysis, without a deployment."""

import json
from pathlib import Path
import tempfile
import unittest

from benchmarks.db_traffic import analyze
from benchmarks.db_traffic.run import layout, markdown, worker_arguments


def performance(evaluator, sampler):
    """A /performance response whose meter panel holds (sent, received, samples)."""
    roles = [
        dict(role=role, total=dict(categories=[[sent, received]], samples=samples))
        for role, (sent, received, samples) in [
            ("evaluator", evaluator),
            ("sampler_aggregator", sampler),
        ]
    ]
    panel = dict(
        panel_id="database_payload_traffic", payload=dict(traffic=dict(roles=roles))
    )
    return dict(updates=[dict(panel=dict(panel_id="busy_rates")), dict(panel=panel)])


def proxy(seconds, c2s, s2c, reports):
    """Proxy counters; each performance report sends 3000 B and gets 100 B."""
    statements = {
        "SELECT record_task_performance($1)": dict(
            c2s=3000 * reports, s2c=100 * reports, executes=reports, rows=0
        ),
        "INSERT INTO publication_histograms(publication_id) VALUES ($1)": dict(
            c2s=c2s - 3000 * reports, s2c=0, executes=1, rows=0
        ),
        "WITH queue_window AS (SELECT id FROM batches)": dict(
            c2s=0, s2c=s2c - 100 * reports, executes=1, rows=4
        ),
    }
    return dict(seconds=seconds, totals=dict(c2s=c2s, s2c=s2c), statements=statements)


class TrafficLayoutTests(unittest.TestCase):
    def test_roles_get_separate_cores_and_evaluators_share_the_rest(self):
        infrastructure, proxies, sampler, evaluators = layout(range(8), 6)
        self.assertEqual(infrastructure, [0, 1])
        self.assertEqual((proxies, sampler), (2, 3))
        self.assertEqual(evaluators, [4, 5, 6, 7, 4, 5])
        with self.assertRaises(ValueError):
            layout(range(4), 1)

    def test_workers_reach_their_role_proxy_without_tls(self):
        arguments = worker_arguments(2, dict(evaluator=6601, sampler=6602))
        # The node names Session.start_pinned_workers gives its workers.
        self.assertEqual(set(arguments), {"bench-s", "bench-e-000", "bench-e-001"})
        self.assertEqual(arguments["bench-s"][0], "--database-url")
        self.assertIn(":6602/", arguments["bench-s"][1])
        self.assertIn(":6601/", arguments["bench-e-001"][1])
        for argument in arguments.values():
            self.assertTrue(argument[1].endswith("?sslmode=disable"))


class TrafficAnalysisTests(unittest.TestCase):
    def test_a_missing_meter_panel_is_reported(self):
        with self.assertRaises(ValueError):
            analyze.meter_totals(dict(updates=[]))
        totals = analyze.meter_totals(performance((10, 20, 3), (40, 50, 6)))
        self.assertEqual(totals["sampler_aggregator"], (40, 50, 6))

    def test_window_rates_coverage_and_markdown(self):
        with tempfile.TemporaryDirectory() as directory:
            out = Path(directory)
            meta = dict(evaluators=2, warmup_seconds=120, measure_seconds=10, run_id=1)
            (out / "meta.json").write_text(json.dumps(meta))
            for tag, t, scale in [("t0", 100.0, 0), ("t1", 110.0, 1)]:
                (out / f"time.{tag}").write_text(f"{t}\n")
                (out / f"meter.{tag}.json").write_text(
                    json.dumps(
                        performance(
                            (1000 + 16384 * scale, 2000 + 10240 * scale, 290 * scale),
                            (5000 + 81920 * scale, 0, 300 * scale),
                        )
                    )
                )
                # Wire: 20 KiB/s each way for both evaluators together.
                evaluators = proxy(50 + 10 * scale, 1 + 204800 * scale, 1 + 204800 * scale, 4 * scale)
                sampler = proxy(50 + 10 * scale, 1 + 102400 * scale, 1 + 20480 * scale, 0)
                (out / f"proxy-evaluator.{tag}.json").write_text(json.dumps(evaluators))
                (out / f"proxy-sampler.{tag}.json").write_text(json.dumps(sampler))
            summary = analyze.analyze(out)
            self.assertTrue((out / "summary.txt").read_text().startswith("evaluator x2"))
        evaluator, sampler = summary["roles"]
        self.assertAlmostEqual(evaluator["wire_up_kib_s_per_worker"], 10)
        self.assertAlmostEqual(evaluator["coverage_up"], 0.08)
        self.assertAlmostEqual(evaluator["coverage_down"], 0.05)
        self.assertAlmostEqual(evaluator["samples_per_second"], 29)
        self.assertAlmostEqual(evaluator["report_bytes_sent"], 3000)
        self.assertAlmostEqual(sampler["coverage_up"], 0.8)
        self.assertIsNone(sampler["report_bytes_sent"])
        text = markdown(summary)
        self.assertIn("2 synthetic evaluators and 1 sampler at ~29 samples/s", text)
        self.assertIn("| Evaluator, per worker | 10 / 10 (20 / 20 for all 2) |", text)
        self.assertIn("| 8% / 5% |", text)
        self.assertIn("a performance report sends 3.0 kB and gets 100 B back", text)
        self.assertIn("| Sampler | 10 / 2.0 | 80% / 0% |", text)
        self.assertIn("`INSERT INTO publication_histograms…` 10 KiB/s up", text)


if __name__ == "__main__":
    unittest.main()
