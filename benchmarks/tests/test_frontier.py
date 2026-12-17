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

    def test_large_fleets_report_less_often_and_measure_longer(self):
        suite = dict(self.suite, max_evaluator_reports_per_second=256)
        f.validate(suite)
        self.assertEqual(
            [f.evaluator_telemetry_interval_ms(suite, n) for n in (16, 512, 1024, 2048)],
            [2000, 2000, 4000, 8000],
        )
        self.assertEqual(f.evaluator_telemetry_interval_ms(self.suite, 2048), 2000)
        self.assertEqual(
            [f.base_measurement_seconds(suite, n) for n in (16, 1024, 2048)], [12, 24, 48]
        )
        card = tomllib.loads(f.card("materialized", 5, suite, workers=2048))
        self.assertEqual(card["evaluator_runner_params"]["performance_snapshot_interval_ms"], 8000)
        self.assertEqual(
            card["sampler_aggregator_runner_params"]["performance_snapshot_interval_ms"], 2000
        )
        with self.assertRaises(ValueError):
            f.validate(dict(self.suite, max_evaluator_reports_per_second=0))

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
            ("workers", [4096]),
            ("modes", ["inference"]),
            ("budget_seconds", 0),
            ("unknown", 4),
            ("insert_concurrency", 0),
            ("insert_concurrency", 1.5),
            ("max_batch_seconds", 30.1),
        ]:
            with self.subTest(key=key), self.assertRaises(ValueError):
                f.validate(dict(self.suite, **{key: value}))

    def test_large_fleets_get_the_longer_window_floor(self):
        self.assertEqual(self.suite["large_fleet_measurement"], dict(workers=64, seconds=24))
        for workers, seconds in [(1, 12), (32, 12), (63, 12), (64, 24), (128, 24), (512, 24)]:
            with self.subTest(workers=workers):
                # Zero delay: neither batch nor generation durations raise the floor.
                point = f.Point("materialized", 0.0, workers, 32768)
                self.assertEqual(f.measurement_seconds(self.suite, point), seconds)
                self.assertEqual(f.base_measurement_seconds(self.suite, workers), seconds)
        # Long batches still lengthen any window beyond the floor.
        slow = f.Point("materialized", 5000.0, 64, 4096)
        self.assertAlmostEqual(f.measurement_seconds(self.suite, slow), 6 * 4096 * 5000 / 1e6)
        # Suites without the setting keep one floor for every fleet size.
        plain = {k: v for k, v in self.suite.items() if k != "large_fleet_measurement"}
        f.validate(plain)
        self.assertEqual(f.measurement_seconds(plain, f.Point("training", 0.0, 128, 32768)), 12)

    def test_large_fleet_window_is_validated(self):
        for value in [
            24,
            dict(workers=64),
            dict(workers=64, seconds=24, extra=1),
            dict(workers=0, seconds=24),
            dict(workers=2049, seconds=24),
            dict(workers=64.0, seconds=24),
            dict(workers=True, seconds=24),
            dict(workers=64, seconds=11),  # shorter than measurement_seconds
            dict(workers=64, seconds=121),
            dict(workers=64, seconds=float("inf")),
            dict(workers=64, seconds="24"),
        ]:
            with self.subTest(value=value), self.assertRaises(ValueError):
                f.validate(dict(self.suite, large_fleet_measurement=value))

    def test_paper_and_smoke_suites_validate_with_the_large_fleet_window(self):
        for overrides in [f.PAPER_SUITE, f.SMOKE_SUITE]:
            suite = f.validate(dict(self.suite, **overrides))
            self.assertEqual(suite["large_fleet_measurement"], dict(workers=64, seconds=24))
        paper = dict(self.suite, **f.PAPER_SUITE)
        self.assertEqual(f.base_measurement_seconds(paper, 16), 12)
        self.assertEqual(f.base_measurement_seconds(paper, 64), 24)

    def test_window_records_host_load_at_both_ends(self):
        from types import SimpleNamespace

        calls = []
        session = SimpleNamespace(
            cli=lambda *args, **kw: calls.append(args) or {"valid": True},
            evaluator_host_cpu=lambda: [],
        )
        live = f.LiveRun(session, Path("unused"), self.suite, "materialized", 0.0)
        live.run = 7
        loads = iter([(10.0, 11.0, 12.0), (20.0, 21.0, 22.0)] * 2)
        with patch.object(f.os, "getloadavg", lambda: next(loads)):
            measured, load = live.observe(24)
            self.assertEqual(measured, {"valid": True})
            self.assertEqual(load, dict(start=[10.0, 11.0, 12.0], end=[20.0, 21.0, 22.0]))
            self.assertIn("24s", calls[0])
            # Evaluators on two other machines: busy share of each machine's CPU time.
            readings = iter([[(100, 1000), (0, 500)], [(150, 1200), (450, 1000)]])
            session.evaluator_host_cpu = lambda: next(readings)
            _, load = live.observe(24)
        self.assertEqual(load["evaluator_hosts_busy"], [0.25, 0.9])

    def test_remote_evaluators_are_split_evenly_and_reach_the_database_by_address(self):
        from unittest.mock import MagicMock

        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp)
            session = f.bench.Session(
                Path("/bin/gammaboard"), output, 600, 150, database_directory=tmp, host="node-a"
            )
            self.assertIn('listen_addresses="127.0.0.1,node-a"', session.instance.read_text())
            worker = tomllib.loads(session.worker_instance.read_text())
            self.assertEqual(
                worker["database"],
                dict(mode="external", url="postgresql://postgres@node-a:5550/gammaboard_db"),
            )
            session.cli = lambda *args, **kw: []
            session.wait_registered = MagicMock()
            with patch.object(f.bench.subprocess, "Popen") as popen:
                session.start_remote_evaluators([["srun", "-w", "b"], ["srun", "-w", "c"]], 5)
            commands = [call.args[0] for call in popen.call_args_list]
            self.assertEqual([c[:3] for c in commands], [["srun", "-w", "b"], ["srun", "-w", "c"]])
            self.assertEqual([c[-2:] for c in commands], [["bench-e-0", "3"], ["bench-e-1", "2"]])
            session.wait_registered.assert_called_once_with(5, 61.25)

    def test_summary_and_report_show_window_load_only_where_read(self):
        from benchmarks import frontier_plots

        def row(rate, load=None):
            row = dict(
                point=f.asdict(f.Point("training", 5.0, 64, 1024)),
                settings=dict(max_batch_size=1024),
                valid=True,
                adequate=True,
                rate=rate,
                accepted_samples=10**6,
                observed_batch_size=1024,
                batches_per_second=100.0,
                rss_bytes=1,
            )
            if load:
                row["window_load_average"] = dict(start=[load[0], 1, 1], end=[load[1], 1, 1])
            return row

        old = f.summarize([row(1e6), row(2e6)])
        self.assertEqual(old["frontier"][0]["window_load_1m"], [None, None])
        self.assertIsNone(frontier_plots.load_text(old["frontier"][0]["window_load_1m"]))
        self.assertNotIn("load average", f.markdown(old))
        new = f.summarize([row(1e6, (300.5, 310.0)), row(2e6, (420.0, 390.2)), row(3e6)])
        self.assertEqual(
            new["frontier"][0]["window_load_1m"], [[300.5, 310.0], [420.0, 390.2], None]
        )
        self.assertEqual(frontier_plots.load_text(new["frontier"][0]["window_load_1m"]), "300–420")
        self.assertIn("load average across these windows: 300–420", f.markdown(new))

        for rows, expected in [([row(1e6)], "—"), ([row(1e6, (5.0, 7.0))], "5–7")]:
            with self.subTest(expected=expected), tempfile.TemporaryDirectory() as tmp:
                directory = Path(tmp)
                f.bench.write_json(
                    directory / "manifest.json",
                    dict(
                        suite=dict(modes=["training"]),
                        status="completed",
                        cpu_model="test",
                        scope="test",
                    ),
                )
                (directory / "results.jsonl").write_text(
                    "".join(f.json.dumps(r) + "\n" for r in rows)
                )
                with patch.object(frontier_plots, "frontier_figure", return_value="frontier.png"):
                    frontier_plots.report(directory)
                html = (directory / "report.html").read_text()
                self.assertIn("host load 1m", html)
                self.assertIn(f"<td>{expected}</td>", html)


if __name__ == "__main__":
    unittest.main()
