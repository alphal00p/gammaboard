"""Synthetic harness result parsing and smoke-entry guards (no deployment)."""

import tempfile
import unittest
from pathlib import Path

from benchmarks import common
from benchmarks.runner import Context
from benchmarks.synthetic import consolidated, smoke, suite, verify


def histogram(samples, bins=2):
    flow = {"entry_count": 0, "sum_weights": 0.0, "sum_weights_squared": 0.0}
    return {
        "kind": "continuous",
        "title": "Synthetic observable",
        "x_min": 0.0,
        "x_max": 1.0,
        "sample_count": samples,
        "bins": [
            {
                "bin_id": i,
                "label": None,
                "x_min": i / bins,
                "x_max": (i + 1) / bins,
                "entry_count": samples // bins,
                "sum_weights": samples / bins,
                "sum_weights_squared": samples / bins,
                "mitigated_fill_count": 0,
            }
            for i in range(bins)
        ],
        "underflow_bin": flow,
        "overflow_bin": flow,
        "statistics": {"in_range_entry_count": samples},
    }


def results(output):
    return {"tasks": [{"name": "measure", "snapshot": {"persisted_output": output}}]}


class HistogramParsingTests(unittest.TestCase):
    def test_receiver_and_definitionless_bundle_are_both_read(self):
        h = {"a": histogram(4)}
        receiver = {"observable_receiver": {"statistics": {"histograms": h}}}
        self.assertEqual(common.histograms(receiver), h)
        self.assertEqual(common.histograms({"bundle": {"histograms": h}}), h)
        self.assertEqual(common.histograms({"estimate": {}}), {})

    def test_moments_and_layouts_cover_receiver_histograms(self):
        component = {
            "name": "real",
            "state": {field: 4.0 for field in verify.MOMENTS},
        }
        output = {
            "estimate": {"components": [component]},
            "observable_receiver": {"statistics": {"histograms": {"a": histogram(4)}}},
        }
        bundle = results(output)
        self.assertEqual(verify.moments(bundle)["histogram/a/1/sum_weights"], 2.0)
        self.assertEqual(
            consolidated.moments(bundle)["histogram/a/statistics/in_range_entry_count"], 4
        )
        self.assertIn("histogram/a/underflow_bin/entry_count", consolidated.moments(bundle))
        self.assertEqual(len(verify.layouts(bundle)["a"]["bins"]), 2)


class AnnotateTests(unittest.TestCase):
    def test_fixture_reference_without_trace(self):
        case = suite.Case("fixed", "values", 0, 1000, 2000)
        fixture = {
            "stream_sha256": "abc",
            "reference_sum": 1000.0,
            "source_samples": 1000,
            "components": ["value"],
        }
        row = consolidated.annotate({}, Path("/nonexistent"), case, fixture)
        self.assertEqual(
            row,
            {
                "stream_sha256": "abc",
                "reference": {"sum": 1000.0, "source_samples": 1000, "component": "value"},
            },
        )


class SmokeGuardTests(unittest.TestCase):
    def context(self, output, **changes):
        values = dict(
            output=output,
            binary=Path("/nonexistent/gammaboard"),
            examples=Path("/nonexistent"),
            python=Path("/nonexistent/python"),
            cpus=(0, 1, 2, 3),
            port_offset=800,
            smoke=True,
        )
        values.update(changes)
        return Context(**values)

    def test_rejects_baseline_and_too_few_cpus_before_deploying(self):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp)
            for changes in [dict(smoke=False), dict(cpus=(0, 1, 2))]:
                with self.subTest(**changes), self.assertRaises(ValueError):
                    smoke.run(self.context(output, **changes))
            self.assertEqual(list(output.iterdir()), [])

    def test_cases_stay_tiny_and_fit_four_cpus(self):
        for case in [*smoke.MATRIX, smoke.FIXED]:
            with self.subTest(case=case.key):
                self.assertEqual(case.workers, 1)
                self.assertLessEqual(case.samples, 5000)
        # verify() compares these two only if they share samples and layout.
        native, process = smoke.MATRIX[1], smoke.MATRIX[2]
        self.assertEqual((native.samples, native.payload), (process.samples, process.payload))
        self.assertEqual(suite.evaluator_args(native), suite.evaluator_args(process))
        self.assertNotEqual(native.backend, process.backend)


if __name__ == "__main__":
    unittest.main()
