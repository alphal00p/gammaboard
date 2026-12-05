import copy
import tempfile
import tomllib
import unittest
from dataclasses import asdict
from pathlib import Path

from benchmarks.synthetic.suite import (
    Case,
    card,
    cases,
    evaluator_args,
    scientific_result,
)


class SyntheticSuiteTests(unittest.TestCase):
    def test_core_pairs_hold_work_and_queue_caps_fixed_without_fixed_batching(self):
        plan = cases()
        self.assertEqual(len({case.key for case in plan}), len(plan))
        for payload in ["values", "sparse", "dense"]:
            for delay in [0, 100, 1000]:
                group = [
                    c
                    for c in plan
                    if c.family == "core"
                    and c.payload == payload
                    and c.delay_us == delay
                ]
                self.assertEqual([c.window for c in group], [0, 1000, 5000, 20000])
                self.assertEqual(len({c.samples for c in group}), 1)
                for c in group:
                    config = tomllib.loads(card(c, Path("/tmp/worker")))
                    self.assertNotIn(
                        "fixed_batch_size",
                        config["sampler_aggregator_runner_params"]["queue"],
                    )
                    self.assertEqual(c.samples % max(1, c.window), 0)
                    self.assertEqual(
                        config["evaluator"]["observables"],
                        evaluator_args(c)["observables"],
                    )

    def test_paired_plan_has_unique_keys_and_common_publication_cadence(self):
        from benchmarks.synthetic.paired import extended_cases

        plan = extended_cases()
        self.assertEqual(len(plan), len({c.key for c in plan}))
        for case in plan:
            params = tomllib.loads(card(case, Path("/tmp/worker")))[
                "sampler_aggregator_runner_params"
            ]
            self.assertNotIn("observable_sync_interval_ms", params)
            self.assertEqual(params["frontend_sync_interval_ms"], 2000)
            self.assertEqual(case.samples % max(case.window, 1), 0)

    def test_verification_does_not_accept_an_absent_planned_trial(self):
        from benchmarks.synthetic.paired import write_expected
        from benchmarks.synthetic.verify import verify

        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            write_expected(output, [Case("core", "values", 0, 0, 1000)], 2)
            with self.assertRaisesRegex(ValueError, "missing 4 planned trials"):
                verify(output)
            progress = verify(output, allow_incomplete=True)
            self.assertFalse(progress["complete"])
            self.assertEqual(len(progress["missing_planned_trials"]), 4)

    def test_summary_uses_only_matching_repetitions(self):
        import json

        from benchmarks.synthetic.report_data import build

        case = Case("control", "values", 0, 0, 1000)
        rows = [
            dict(
                asdict(case),
                case=case.key,
                branch=branch,
                repeat=repeat,
                task_seconds=seconds,
            )
            for branch, repeat, seconds in [
                ("main", 0, 10.0),
                ("current", 0, 5.0),
                ("current", 1, 999.0),
            ]
        ]
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory)
            (output / "measurements.json").write_text(json.dumps(rows))
            summary = build(output)
            self.assertEqual(summary[0]["pairs"], 1)
            self.assertEqual(summary[0]["speedup"], 2.0)

    def test_transport_controls_use_equal_layout_and_sample_budgets(self):
        for window in [0, 5000]:
            group = [
                c for c in cases() if c.family == "transport" and c.window == window
            ]
            self.assertEqual({c.backend for c in group}, {"native", "binary", "json"})
            self.assertEqual(
                len({(c.samples, c.max_batch, c.max_generation) for c in group}), 1
            )
            self.assertTrue(
                all(evaluator_args(c) == evaluator_args(group[0]) for c in group)
            )

    def test_result_check_rejects_incomplete_counts_missing_histograms_and_wrong_totals(
        self,
    ):
        case = Case("core", "sparse", 0, 1000, 2000, bins=1)
        state = {"count": 2000, "sum_weighted_value": 2000.0}
        histogram = {"sample_count": 2000, "bins": [{"sum_weights": 2000.0}]}
        task = {
            "name": "measure",
            "state": "completed",
            "samples": 2000,
            "snapshot": {
                "persisted_output": {
                    "estimate": {"components": [{"name": "real", "state": state}]},
                    "bundle": {
                        "histograms": {
                            str(i): copy.deepcopy(histogram) for i in range(8)
                        }
                    },
                }
            },
        }
        bundle = {"tasks": [task]}
        self.assertTrue(scientific_result(bundle, case)["valid"])
        for change in ["samples", "histogram", "total"]:
            bad = copy.deepcopy(bundle)
            if change == "samples":
                bad["tasks"][0]["samples"] = 1999
            elif change == "histogram":
                bad["tasks"][0]["snapshot"]["persisted_output"]["bundle"][
                    "histograms"
                ].pop("0")
            else:
                bad["tasks"][0]["snapshot"]["persisted_output"]["estimate"][
                    "components"
                ][0]["state"]["sum_weighted_value"] = 0
            with self.assertRaises(ValueError):
                scientific_result(bad, case)


if __name__ == "__main__":
    unittest.main()
