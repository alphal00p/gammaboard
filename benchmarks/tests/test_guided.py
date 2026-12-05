import unittest
import json
from collections import defaultdict
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

from benchmarks.synthetic.guided import arm_environment, evaluator_config, trial_order, verify_methods


class GuidedStudyTests(unittest.TestCase):
    def test_method_checks_preserve_cross_method_failure_and_within_method_errors(self):
        with TemporaryDirectory() as name:
            output = Path(name)
            arms = ["SingleParametric--uniform-prefetch", "SummedFunctionMap--uniform-prefetch"]
            (output / "inputs.json").write_text(json.dumps({"arms": dict.fromkeys(arms, {})}))
            (output / "expected-cohort.json").write_text(json.dumps([[arm, 0, "case"] for arm in arms]))
            for arm in arms:
                (output / arm).mkdir()
            checked = []

            def verifier(directory, allow_incomplete):
                expected = json.loads((directory / "expected-cohort.json").read_text())
                if directory == output:
                    raise ValueError("cross-method histogram difference")
                self.assertEqual(len(expected), 1)
                self.assertTrue((directory / expected[0][0]).is_symlink())
                checked.append(expected[0][0])
                return {"valid": True, "complete": True, "trials": 1,
                        "samples": 1000, "allocated_core_hours": 0.1}

            with patch("benchmarks.synthetic.guided.verify", side_effect=verifier):
                result = verify_methods(output)
            self.assertEqual(checked, arms)
            self.assertFalse(result["valid"])
            self.assertTrue(result["within_method_valid"])
            self.assertEqual(result["trials"], 2)
            self.assertIn("histogram difference", result["cross_method"]["error"])
            with patch("benchmarks.synthetic.guided.verify", side_effect=ValueError("within-method difference")):
                with self.assertRaisesRegex(ValueError, "within-method difference"):
                    verify_methods(output)

    def test_runtime_method_override_preserves_original_and_prior_commands(self):
        source = {"kind": "gammaloop", "state_folder": "frozen-state",
                  "graph_groups": [5], "preprocessing": {"commands": ["existing"]}}
        config = evaluator_config(source, "SummedFunctionMap")
        self.assertNotIn("read_only", source["preprocessing"])
        self.assertEqual(source["preprocessing"]["commands"], ["existing"])
        self.assertTrue(config["preprocessing"]["read_only"])
        self.assertEqual(config["graph_groups"], [5])
        self.assertEqual(config["preprocessing"]["commands"][0], "existing")
        self.assertIn('evaluator_method = "SummedFunctionMap"',
                      config["preprocessing"]["commands"][1])
        for method in ["Other", "summed_function_map"]:
            with self.assertRaises(ValueError):
                evaluator_config(source, method)

    def test_repeats_counterbalance_each_case_even_with_reversed_case_traversal(self):
        arms = ["uniform-prefetch", "uniform-demand", "guided2-demand"]
        for count in [1, 2, 3, 4]:
            cases = list(range(count))
            actual = list(trial_order(cases, arms, 2))
            self.assertEqual(len(actual), count * len(arms) * 2)
            self.assertEqual(set(actual), {
                (repeat, case, arm)
                for repeat in [0, 1] for case in cases for arm in arms
            })
            order = defaultdict(list)
            for repeat, case, arm in actual:
                order[repeat, case].append(arm)
            for case in cases:
                self.assertEqual(order[0, case], order[1, case][::-1])

    def test_controls_can_disable_prefetch_without_enabling_guided_sizing(self):
        self.assertEqual(arm_environment("uniform-prefetch"), {})
        self.assertEqual(arm_environment("uniform-demand"), {
            "GAMMABOARD_BENCH_NO_TRAINING_PREFETCH": "1"
        })
        with self.assertRaises(ValueError):
            arm_environment("guided0-demand")

    def test_percentage_floor_is_independent_of_prefetch_and_validated(self):
        self.assertEqual(arm_environment("guided2min5-prefetch"), {
            "GAMMABOARD_BENCH_GUIDED_FACTOR": "2",
            "GAMMABOARD_BENCH_GUIDED_MIN_PERCENT": "5",
        })
        self.assertNotIn("GAMMABOARD_BENCH_GUIDED_MIN_PERCENT", arm_environment("guided2-demand"))
        for arm in ["guided2min101-demand", "guided2min-5-demand", "guided2minnan-demand"]:
            with self.assertRaises(ValueError):
                arm_environment(arm)


if __name__ == "__main__":
    unittest.main()
