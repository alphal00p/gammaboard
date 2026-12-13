"""Card generation for the fixed-stream trials."""

import tomllib
import unittest

from benchmarks.synthetic.consolidated import make_card
from benchmarks.synthetic.suite import Case


class ConsolidatedCardTests(unittest.TestCase):
    def test_policy_reaches_the_queue_and_sampler_never_adapts(self):
        case = Case("physics", "values", 0, 1000, 5000)
        fixture = {
            "evaluator": {"kind": "symbolica"},
            "components": ["value"],
            "stream": "/fixed.json",
        }
        environment = {"python": "/venv/bin/python", "fixed_sampler": "/fixed.py"}
        for policy in [None, "auto", "uniform", "guided"]:
            with self.subTest(policy=policy):
                text = make_card(case, {}, fixture, environment, {}, policy)
                card = tomllib.loads(text)
                queue = card["sampler_aggregator_runner_params"]["queue"]
                self.assertEqual(queue.get("training_scheduling"), policy)
                task = card["task_queue"][0]
                self.assertEqual(task["checkpoint"]["interval_samples"], 0)
                self.assertEqual(
                    task["sampler"]["config"]["args"],
                    {"path": "/fixed.json", "window": 1000, "samples": 5000},
                )


if __name__ == "__main__":
    unittest.main()
