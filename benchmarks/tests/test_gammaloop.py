"""GammaLoop A/B tables, transport summaries and hepkit smoke inputs (no deployment)."""

import tempfile
import tomllib
import unittest
from pathlib import Path

from benchmarks import gammaloop_ab
from benchmarks.gammaloop_transport import run as transport
from benchmarks.hepkit import run as pipeline
from benchmarks.hepkit import setup, smoke
from benchmarks.runner import Context


def trial(backend, phase, seconds, samples=4096, histogram="h"):
    return dict(
        backend=backend, phase=phase, seconds=seconds, samples=samples,
        integral={"real": dict(mean=1.0, stderr=0.1)}, histogram_sha256=histogram, histogram_count=6,
        diagnostics_samples=samples, diagnostic_counters={"count_total": samples},
    )


def context(root, **changes):
    values = dict(
        output=Path(root), binary=Path(root) / "gammaboard", examples=Path(root), python=Path("python"),
        cpus=(0, 1, 2, 3), port_offset=700, smoke=True, gammaloop_state=None,
    )
    return Context(**{**values, **changes})


class GammaLoopTableTests(unittest.TestCase):
    def test_table_one_reports_mean_sample_stdev_and_mean_ratio(self):
        rows = [trial("native", "train", s) for s in (10.0, 12.0, 14.0)]
        rows += [trial("process", "train", s) for s in (11.0, 13.0, 15.0)]
        rows += [trial(b, "inference", 5.0) for b in ("native", "process") for _ in range(3)]
        table = gammaloop_ab.table_one(rows)
        self.assertEqual([r["stage"] for r in table], ["Training", "Inference"])
        self.assertAlmostEqual(table[0]["native_mean_seconds"], 12.0)
        self.assertAlmostEqual(table[0]["native_stdev_seconds"], 2.0)
        self.assertAlmostEqual(table[0]["ratio"], 13.0 / 12.0)
        markdown = gammaloop_ab.table_markdown(table)
        self.assertIn("| Stage | Samples | Native (s) | Process (s) | Ratio |", markdown)
        self.assertIn("| Training | 4,096 | 12.00 ± 2.00 | 13.00 ± 2.00 | 1.083 |", markdown)

    def test_single_repetition_has_no_standard_deviation(self):
        rows = [trial(b, p, 2.0) for b in ("native", "process") for p in ("train", "inference")]
        table = gammaloop_ab.table_one(rows)
        self.assertIsNone(table[0]["process_stdev_seconds"])
        self.assertIn("| Inference | 4,096 | 2.00 | 2.00 | 1.000 |", gammaloop_ab.table_markdown(table))

    def test_unequal_budgets_are_rejected(self):
        rows = [trial("native", "train", 1.0), trial("process", "train", 1.0, samples=2048)]
        rows += [trial(b, "inference", 1.0) for b in ("native", "process")]
        with self.assertRaisesRegex(ValueError, "different sample budgets"):
            gammaloop_ab.table_one(rows)

    def test_scientific_checks_require_exact_agreement_per_pair(self):
        rows = [trial(b, p, 1.0) for b in ("native", "process") for p in ("train", "inference")]
        self.assertTrue(all(c["passed"] for c in gammaloop_ab.scientific_checks(rows)))
        rows[-1] = trial("process", "inference", 1.0, histogram="other")
        failed = [c for c in gammaloop_ab.scientific_checks(rows) if not c["passed"]]
        self.assertEqual([(c["phase"], c["histograms_equal"]) for c in failed], [("inference", False)])

    def test_cards_are_valid_toml_with_matching_budgets(self):
        params = dict(state_folder="/state", integrand_name="1L", preprocessing=dict(read_only=True))
        samples = dict(train=2048, inference=4096)
        native = tomllib.loads(gammaloop_ab.card("native", params, Path("/w/gammaloop_process"), samples, 512))
        process = tomllib.loads(gammaloop_ab.card("process", params, Path("/w/gammaloop_process"), samples, 512, "json"))
        self.assertEqual(native["evaluator"]["kind"], "gammaloop")
        self.assertEqual(process["evaluator"]["command"], ["/w/gammaloop_process", "--observable-format", "json"])
        self.assertEqual(process["evaluator"]["args"], params)
        for card in (native, process):
            self.assertEqual([t["stop_condition"]["max_samples"] for t in card["task_queue"]], [2048, 4096])

    def test_state_hashes_ignore_gammaloop_load_logs(self):
        with tempfile.TemporaryDirectory() as root:
            state = Path(root)
            (state / "state_manifest.toml").write_text("x")
            before = gammaloop_ab.state_hashes(state)
            (state / "logs").mkdir()
            (state / "logs/gammalog.jsonl").write_text("{}")
            self.assertEqual(gammaloop_ab.state_hashes(state), before)
            (state / "state_manifest.toml").write_text("y")
            self.assertNotEqual(gammaloop_ab.state_hashes(state), before)


class TransportSummaryTests(unittest.TestCase):
    def test_medians_per_mode_and_process_ratios(self):
        def mode(seconds):
            return dict(initialization_seconds=0.5, seconds=seconds, reference={})

        profile = {"rows": [dict(
            batch_size=128, calls=3, samples=384, frame=dict(payload_bytes=1000),
            production=dict(
                native_observables=mode([0.010, 0.012, 0.050]), process_observables=mode([0.011, 0.013, 0.014]),
                native_values=mode([0.008, 0.008, 0.008]), process_values=mode([0.004, 0.004, 0.004]),
            ),
        )]}
        (row,) = transport.summarize(profile)
        self.assertAlmostEqual(row["native_observables"]["median_call_seconds"], 0.012)
        self.assertAlmostEqual(row["native_observables"]["microseconds_per_sample"], 1e6 * 0.012 / 128)
        self.assertAlmostEqual(row["observables_ratio"], 0.013 / 0.012)
        self.assertAlmostEqual(row["values_ratio"], 0.5)
        self.assertIn("| 128 | 93.8 | 101.6 | 1.083 | 62.5 | 31.2 | 0.500 |", transport.markdown([row]))


class HepkitSmokeTests(unittest.TestCase):
    def test_replay_fixture_is_deterministic_and_weights_conditional_leaves(self):
        domain = {"discrete": {"branches": [
            {"index": 0, "domain": {"rectangular": {"discrete_cardinalities": [], "continuous_dims": 2}}},
            {"index": 1, "domain": {"rectangular": {"discrete_cardinalities": [2], "continuous_dims": 1}}},
        ]}}
        fixture = setup.replay_fixture(domain, count=64)
        self.assertEqual(fixture, setup.replay_fixture(domain, count=64))
        weights = {tuple(p["discrete"]): p["sampler_weight"] for p in fixture["samples"]}
        self.assertEqual(weights, {(0,): 2.0, (1, 0): 4.0, (1, 1): 4.0})
        self.assertTrue(all(len(p["continuous"]) == (2 if p["discrete"] == [0] else 1) for p in fixture["samples"]))

    def test_smoke_case_is_tiny_and_checkpoints_on_a_feedback_barrier(self):
        case = smoke.CASE
        self.assertLessEqual(case.samples, 4096)
        self.assertEqual(case.workers + 3, 4)
        # verify.py expects periodic saves exactly on checkpoint multiples.
        self.assertEqual(case.checkpoint % case.window, 0)
        self.assertEqual(case.samples % case.checkpoint, 0)

    def test_scientific_reads_receiver_histograms(self):
        histogram = dict(sample_count=4, kind="discrete", bins=[dict(bin_id=0, entry_count=4, sum_weights=1.0)],
                         underflow_bin=dict(entry_count=0), overflow_bin=dict(entry_count=0), statistics={})
        output = {"estimate": {"components": []}, "observable_receiver": {"statistics": {"histograms": {"h": histogram}}}}
        self.assertEqual(pipeline.scientific(output)["histogram/h"]["sample_count"], 4)

    def test_entries_refuse_missing_state_and_hepkit_baseline(self):
        with tempfile.TemporaryDirectory() as root:
            for entry in (gammaloop_ab.run, transport.run, smoke.run):
                with self.subTest(entry=entry.__module__):
                    with self.assertRaisesRegex(RuntimeError, "prepare_gammaloop"):
                        entry(context(root))
            with self.assertRaisesRegex(RuntimeError, "smoke-only"):
                smoke.run(context(root, smoke=False, gammaloop_state=Path(root)))
            self.assertEqual(list(Path(root).iterdir()), [])


if __name__ == "__main__":
    unittest.main()
