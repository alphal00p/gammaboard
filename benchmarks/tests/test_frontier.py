from pathlib import Path
import tomllib
import unittest
from unittest.mock import patch
import tempfile

from benchmarks import frontier as f


class FrontierTests(unittest.TestCase):
    def setUp(self):
        self.suite = f.validate(
            tomllib.loads((f.bench.ROOT / "benchmarks/frontier.toml").read_text())
        )

    def test_modes_use_distinct_payloads_and_fixed_training_window(self):
        for mode in f.MODES:
            card = tomllib.loads(f.card(mode, 321, self.suite))
            task = card["task_queue"][-1]
            config = task["sampler"]["config"]
            self.assertEqual(card["evaluator"]["cpu_iterations_per_sample"], 0)
            self.assertEqual(card["evaluator"]["value_coordinate"], 0)
            self.assertEqual(card["evaluator"]["timing"]["per_sample_seconds"], 0.000321)
            self.assertAlmostEqual(
                card["evaluator"]["timing"]["sigma_per_sample_seconds"], 0.0000321
            )
            self.assertEqual(card["evaluator"]["timing"]["seed"], 1234)
            self.assertEqual(
                set(card["evaluator"]["timing"]),
                {"per_sample_seconds", "sigma_per_sample_seconds", "seed"},
            )
            self.assertEqual(
                config["kind"], "havana_inference" if mode == "rng" else "naive_monte_carlo"
            )
            self.assertEqual(
                config.get("training_window_samples"), 10**12 if mode == "training" else None
            )
            self.assertGreaterEqual(card["sampler_aggregator_runner_params"]["queue"]["max_generation_size"], 16)
            self.assertNotIn("max_generation_size", config)
            if mode == "rng":
                self.assertEqual(len(card["task_queue"]), 2)

    def test_invalid_point_is_rejected_before_starting_any_processes(self):
        from types import SimpleNamespace

        with tempfile.TemporaryDirectory() as tmp:
            points = Path(tmp) / "points.json"
            f.bench.write_json(points, [f.asdict(f.Point("rng", 0, 1024, 1024))])
            args = SimpleNamespace(
                suite=f.bench.ROOT / "benchmarks/frontier.toml",
                budget=None,
                points=points,
                search=False,
            )
            with patch.object(f.bench, "Session") as session, self.assertRaisesRegex(
                ValueError, "invalid validation point"
            ):
                f.execute(args)
            session.assert_not_called()

    def test_invalid_config_rejected(self):
        for key, value in [
            ("eval_us", [float("nan")]),
            ("eval_us", [-1]),
            ("workers", [1, 1]),
            ("workers", [1024]),
            ("modes", ["inference"]),
            ("budget_seconds", 0),
            ("unknown", 4),
            ("insert_concurrency", 0),
            ("insert_concurrency", 1.5),
            ("max_batch_seconds", 30.1),
        ]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                f.validate(dict(self.suite, **{key: value}))


if __name__ == "__main__":
    unittest.main()
