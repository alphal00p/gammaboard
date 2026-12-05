import json
import tempfile
import tomllib
import unittest
from collections import defaultdict
from dataclasses import asdict
from pathlib import Path
from types import SimpleNamespace

from benchmarks.synthetic.consolidated import (
    make_card,
    ordering,
    plan,
    scale_budgets,
    validate,
)
from benchmarks.synthetic.suite import Case
from benchmarks.synthetic.trace_report import training_windows
from benchmarks.synthetic.process_usage import summarize_task


class ConsolidatedTests(unittest.TestCase):
    def test_long_controls_change_only_sample_budgets_and_leave_plan_immutable(self):
        original = plan()
        scaled = scale_budgets(original, 10)
        for before, after in zip(original, scaled):
            self.assertEqual(after["case"]["samples"], before["case"]["samples"] * 10)
            restored = json.loads(json.dumps(after))
            restored["case"]["samples"] = before["case"]["samples"]
            self.assertEqual(restored, before)
        self.assertEqual(original, plan())
        with self.assertRaises(ValueError):
            scale_budgets(original, 0)

    def test_validation_cache_does_not_hide_changed_scientific_output(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            case = Case("unit", "values", 0, 0, 10)
            (root / "expected-cohort.json").write_text(
                json.dumps([[a, 0, case.key] for a in ["main", "regular"]])
            )
            for arm in ["main", "regular"]:
                directory = root / arm / "trial-00-test"
                directory.mkdir(parents=True)
                state = {
                    key: 10
                    for key in [
                        "count",
                        "sum_abs",
                        "sum_cu",
                        "sum_four",
                        "sum_sq",
                        "sum_weighted_value",
                    ]
                }
                bundle = {
                    "tasks": [
                        {
                            "name": "measure",
                            "state": "completed",
                            "samples": 10,
                            "snapshot": {
                                "persisted_output": {
                                    "components": [{"name": "value", "state": state}]
                                }
                            },
                        }
                    ]
                }
                (directory / "results.json").write_text(json.dumps(bundle))
                (directory / "measurement.json").write_text(
                    json.dumps(
                        {
                            "branch": arm,
                            "repeat": 0,
                            "case": case.key,
                            "samples": 10,
                            "allocated_core_seconds": 1,
                        }
                    )
                )
                (directory / "case.json").write_text(json.dumps(asdict(case)))
                (directory / "cleanup.json").write_text(
                    json.dumps(
                        {
                            "clean": True,
                            "errors": [],
                            "runtime_directory": str(directory / "removed"),
                        }
                    )
                )
            cache = {}
            self.assertTrue(validate(root, cache=cache)["complete"])
            path = root / "regular/trial-00-test/results.json"
            bundle = json.loads(path.read_text())
            bundle["tasks"][0]["snapshot"]["persisted_output"]["components"][0][
                "state"
            ]["sum_sq"] = 11.125
            path.write_text(json.dumps(bundle))
            with self.assertRaisesRegex(ValueError, "moment differs"):
                validate(root, cache=cache)

    def test_partial_draw_metrics_cover_true_training_windows(self):
        draws = [
            {
                "id": start,
                "samples": size,
                "start": start / 1000,
                "end": start / 1000 + 0.01,
            }
            for start, size in [(0, 2000), (2000, 2000), (4000, 1000), (5000, 127)]
        ]
        feedback = {d["id"]: {"end": d["end"] + 0.1} for d in draws}
        windows = training_windows(draws, feedback, 5000, 5127)
        self.assertEqual(
            [(w[0]["samples"], w[2]) for w in windows], [(5000, 3), (127, 1)]
        )
        self.assertEqual(windows[0][1], feedback[4000])
        del feedback[2000]
        with self.assertRaises(ValueError):
            training_windows(draws, feedback, 5000, 5127)

    def test_process_cpu_is_interpolated_with_coverage_and_counter_checks(self):
        with tempfile.TemporaryDirectory() as name:
            path = Path(name)
            rows = [
                {
                    "pid": 1,
                    "start_ticks": 1,
                    "role": "sampler",
                    "observed_at": t,
                    "tree_cpu_seconds": cpu,
                }
                for t, cpu in [(0, 0), (30, 60)]
            ]
            file = path / "process-usage.jsonl"
            file.write_text("\n".join(map(json.dumps, rows)))
            result = summarize_task(
                path, "1970-01-01T00:00:10+00:00", "1970-01-01T00:00:20+00:00"
            )
            self.assertTrue(result["valid"])
            self.assertEqual(result["coverage_min"], 1)
            self.assertAlmostEqual(result["sampler_cpu_seconds"], 20)
            rows[1]["tree_cpu_seconds"] = -1
            file.write_text("\n".join(map(json.dumps, rows)))
            self.assertFalse(
                summarize_task(
                    path, "1970-01-01T00:00:10+00:00", "1970-01-01T00:00:20+00:00"
                )["valid"]
            )

    def test_three_versions_occupy_every_position_once_per_case(self):
        arms = ["main", "regular", "automatic"]
        cases = list(range(4))
        positions = defaultdict(list)
        orders = defaultdict(list)
        for repeat, case, arm in ordering(cases, arms, 3):
            orders[repeat, case].append(arm)
        for (repeat, case), order in orders.items():
            for i, arm in enumerate(order):
                positions[case, arm].append(i)
        for values in positions.values():
            self.assertEqual(sorted(values), [0, 1, 2])

    def test_plan_has_unique_cases_and_preserves_inference_and_regression_guards(self):
        cases = [Case(**spec["case"]) for spec in plan()]
        self.assertEqual(len(cases), len({case.key for case in cases}))
        for family in ["nlo-vector", "nlo-full", "gg-hhh", "symbolica"]:
            self.assertEqual(
                {c.window for c in cases if c.family == family}, {0, 1000, 5000, 20000}
            )
        self.assertTrue(
            any(
                c.window == 20000 and c.max_batch == 1024 and c.delay_us == 1000
                for c in cases
            )
        )
        self.assertTrue(any(c.samples % c.window for c in cases if c.window))
        self.assertTrue(any(c.max_generation < c.window for c in cases))

    def test_new_policy_is_not_sent_to_old_versions_and_sampler_never_adapts(self):
        case = Case("physics", "values", 0, 1000, 5000)
        fixture = {
            "evaluator": {"kind": "symbolica"},
            "components": ["value"],
            "stream": "/fixed.json",
        }
        environment = {"python": "/venv/bin/python", "fixed_sampler": "/fixed.py"}
        for policy in [None, "auto", "regular", "guided"]:
            card = tomllib.loads(make_card(case, {}, fixture, environment, {}, policy))
            queue = card["sampler_aggregator_runner_params"]["queue"]
            self.assertEqual(queue.get("training_scheduling"), policy)
            task = card["task_queue"][0]
            self.assertEqual(task["checkpoint"]["interval_samples"], 0)
            self.assertEqual(
                task["sampler"]["config"]["args"],
                {"path": "/fixed.json", "window": 1000, "samples": 5000},
            )


try:
    from gammaboard_process import Domain, GenerationStatus
    from benchmarks.synthetic.fixed_sampler import FixedSampler
except ImportError:
    FixedSampler = None


@unittest.skipIf(FixedSampler is None, "requires SDK and NumPy")
class FixedSamplerTests(unittest.TestCase):
    def test_repetition_partial_draws_final_window_and_recovery_preserve_stream(self):
        domain = Domain.from_dict(
            {
                "rectangular": {
                    "continuous_dims": 1,
                    "discrete_cardinalities": [],
                    "strata_dims": 0,
                }
            }
        )
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "stream.json"
            path.write_text(
                json.dumps(
                    {
                        "stratification": None,
                        "samples": [
                            {
                                "continuous": [i / 5],
                                "discrete": [],
                                "sampler_weight": i + 1.0,
                            }
                            for i in range(5)
                        ],
                    }
                )
            )
            for window in [0, 1, 4, 10]:
                for draw in [1, 3, 100]:
                    args = {"path": str(path), "window": window, "samples": 23}
                    sampler = FixedSampler(domain=domain, **args)
                    values = []
                    pending = []
                    while True:
                        batch = sampler.generate(draw)
                        if batch is GenerationStatus.FINISHED:
                            break
                        if batch is GenerationStatus.WAITING:
                            for size in pending:
                                sampler.feedback(SimpleNamespace(values=[0] * size))
                            pending.clear()
                            continue
                        values.extend(batch.weights.tolist())
                        if window:
                            pending.append(len(batch.weights))
                        sampler = FixedSampler.from_snapshot(
                            snapshot=sampler.snapshot(), domain=domain, init_args=args
                        )
                    self.assertEqual(values, [(i % 5) + 1.0 for i in range(23)])
                    self.assertEqual(sampler.returned, 23 if window else 0)
                    self.assertFalse(sampler.pending)
