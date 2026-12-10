"""Smoke test of the consolidated suite's card generation."""

import tomllib
import unittest

from benchmarks.synthetic.consolidated import arm_policy, make_card
from benchmarks.synthetic.suite import Case


class ConsolidatedCardTests(unittest.TestCase):
    def test_policy_reaches_only_the_selector_build_and_sampler_never_adapts(self):
        case = Case("physics", "values", 0, 1000, 5000)
        fixture = {
            "evaluator": {"kind": "symbolica"},
            "components": ["value"],
            "stream": "/fixed.json",
        }
        environment = {"python": "/venv/bin/python", "fixed_sampler": "/fixed.py"}
        for arm, policy in [
            ("main", None),
            ("regular", None),
            ("automatic", "auto"),
            ("automatic:uniform", "uniform"),
            ("automatic:guided", "guided"),
        ]:
            with self.subTest(arm=arm):
                self.assertEqual(arm_policy(arm)[1], policy)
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
        # `regular` was renamed `uniform`; only the selector takes a policy.
        for arm in ["automatic:regular", "main:uniform"]:
            with self.subTest(arm=arm), self.assertRaises(ValueError):
                arm_policy(arm)


if __name__ == "__main__":
    unittest.main()
