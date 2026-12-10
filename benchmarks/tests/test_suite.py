"""CLI planning, failure reporting and private deployment cleanup."""

import contextlib
import fcntl
import io
import json
import os
from pathlib import Path
import tempfile
import time
import unittest
from unittest.mock import Mock, patch
from benchmarks import cli as benchmark
from benchmarks import common as bench


class SuiteTests(unittest.TestCase):
    def test_frontier_plan_is_sparse_and_feedback_modes_are_paired(self):
        args = benchmark.parser().parse_args(["plan", "--workers", "1", "16", "--cpu-limit", "8"])
        with patch.object(benchmark, "physical_cpus", return_value=list(range(8))):
            suite = benchmark.frontier_suite(args)
        self.assertEqual(suite["workers"], [1, 16])
        self.assertEqual(suite["modes"], ["materialized", "training"])
        self.assertLess(suite["infrastructure_cores"], 8)

    def test_frontier_plan_requires_three_available_cores(self):
        for available, limit in [(1, None), (2, None), (8, 2)]:
            with self.subTest(available=available, limit=limit):
                args = benchmark.parser().parse_args(["plan"])
                args.cpu_limit = limit
                with patch.object(benchmark, "physical_cpus", return_value=list(range(available))):
                    with self.assertRaisesRegex(ValueError, "at least three physical cores"):
                        benchmark.frontier_suite(args)
        args = benchmark.parser().parse_args(["plan"])
        with patch.object(benchmark, "physical_cpus", return_value=list(range(3))):
            suite = benchmark.frontier_suite(args)
        self.assertEqual(suite["infrastructure_cores"], 2)
        self.assertEqual(suite["sampler_io_threads"], 1)

    def session(self, root):
        session = bench.Session.__new__(bench.Session)
        session.directory = root / "private"
        session.directory.mkdir()
        session.output = root
        session.keep_instance = False
        session.binary = root / "gammaboard"
        session.instance = session.directory / "instance.toml"
        session.endpoint = "http://127.0.0.1:4000"
        session.workers = []
        session.cli = Mock()
        session.db_command = Mock()
        return session

    def test_cleanup_success_removes_only_private_database_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            session = self.session(root)
            session.__exit__(None)
            self.assertFalse(session.directory.exists())
            self.assertTrue(root.exists())
            session.db_command.assert_called_once_with("stop")
            receipt = (root / "cleanup.json").read_text()
            self.assertEqual(json.loads(receipt)["clean"], True)
            self.assertEqual(json.loads(receipt)["retained"], False)
            self.assertNotIn(str(session.directory), receipt)

    def test_retention_stops_processes_and_records_reopen_command(self):
        with tempfile.TemporaryDirectory() as tmp:
            root=Path(tmp)
            session=self.session(root)
            session.keep_instance=True
            session.__exit__(None)
            self.assertTrue(session.directory.exists())
            session.db_command.assert_called_once_with("stop")
            receipt=json.loads((root/"retained-instance.json").read_text())
            self.assertTrue(receipt["processes_stopped"])
            self.assertIn("--instance",receipt["restart_command"])
            self.assertNotIn("--workers",receipt["restart_command"])

    def test_database_cleanup_failure_is_visible_and_retains_diagnostics(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            session = self.session(root)
            session.db_command.side_effect = RuntimeError("stop failed")
            with contextlib.redirect_stderr(io.StringIO()), self.assertRaisesRegex(
                RuntimeError, "stop failed"
            ):
                session.__exit__(None)
            self.assertTrue(session.directory.exists())
            receipt = (root / "cleanup.json").read_text()
            self.assertFalse(json.loads(receipt)["clean"])
            self.assertTrue(json.loads(receipt)["retained"])
            self.assertNotIn(str(session.directory), receipt)

    def test_prune_removes_only_stale_idle_deployments(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            names = ["gmb-scale-stale", "gmb-scale-recent", "gmb-scale-running"]
            names += ["gmb-scale-database", "other-stale"]
            for name in names:
                (root / name).mkdir()
            pid = root / "gmb-scale-database/resources/db/postgres/postmaster.pid"
            pid.parent.mkdir(parents=True)
            pid.write_text(f"{os.getpid()}\n")
            old = time.time() - (bench.RETAINED_DAYS + 1) * 86400
            with (root / "gmb-scale-running/.lock").open("a") as held:
                fcntl.flock(held, fcntl.LOCK_EX)
                for name in names:
                    if name != "gmb-scale-recent":
                        os.utime(root / name, (old, old))
                bench.prune_retained(root)
            remaining = sorted(p.name for p in root.iterdir())
            self.assertEqual(remaining, sorted(set(names) - {"gmb-scale-stale"}))

    def test_cleanup_does_not_mask_existing_measurement_failure(self):
        with tempfile.TemporaryDirectory() as tmp:
            session = self.session(Path(tmp))
            session.db_command.side_effect = RuntimeError("stop failed")
            with contextlib.redirect_stderr(io.StringIO()):
                session.__exit__(RuntimeError)
            self.assertTrue(session.directory.exists())

    def test_suite_harnesses_share_an_immutable_input_snapshot(self):
        from benchmarks import runner

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            (repo / "benchmarks").mkdir(parents=True)
            (repo / "benchmarks" / "cli.py").write_text("original")
            (repo / "migrations").mkdir()
            (repo / "migrations" / "001.sql").write_text("migration")
            build = root / "build"
            (build / "examples").mkdir(parents=True)
            binary = build / "gammaboard"
            binary.write_bytes(b"original executable")
            (build / "gb").write_bytes(b"original cli")
            (build / "examples" / "campaign_tick").write_bytes(b"example")
            output = root / "suite"
            (output / "frontier").mkdir(parents=True)
            (output / "protocol").mkdir()
            with patch.object(bench, "ROOT", repo), patch.dict(bench.os.environ):
                bench.os.environ.pop("GAMMABOARD_MIGRATIONS_DIR", None)
                inputs = runner.snapshot(output, binary, build / "examples", ["campaign_tick"])
                binary.write_bytes(b"later rebuild")
                first, hashes = bench.preserve_inputs(output / "frontier", inputs / "gammaboard")
                second, later_hashes = bench.preserve_inputs(output / "protocol", first)
                self.assertEqual(first, inputs / "gammaboard")
                self.assertEqual(second, first)
                self.assertEqual(second.read_bytes(), b"original executable")
                self.assertEqual(second.with_name("gb").read_bytes(), b"original cli")
                self.assertEqual((inputs / "examples/campaign_tick").read_bytes(), b"example")
                self.assertEqual(hashes, later_hashes)
                self.assertEqual(
                    Path(bench.os.environ["GAMMABOARD_MIGRATIONS_DIR"]), inputs / "migrations"
                )
                self.assertFalse((output / "frontier/inputs").exists())
                # A standalone family run snapshots its own inputs.
                own, _ = bench.preserve_inputs(output / "protocol", binary)
                self.assertEqual(own, output / "protocol/inputs/gammaboard")
                self.assertEqual(own.read_bytes(), b"later rebuild")

    def test_suite_keeps_going_and_reports_failures(self):
        from benchmarks import runner

        def ok(ctx):
            (ctx.output / "report.html").write_text("ok")
            return dict(summary=dict(value=1), markdown="| a |\n|---|\n| 1 |", files=[])

        def broken(ctx):
            raise RuntimeError("drifted")

        harnesses = (
            runner.Harness("first", "first", 1),
            runner.Harness("second", "second", 1),
            runner.Harness("physics", "physics", 1, gammaloop=True),
        )
        modules = dict(first=ok, second=broken)
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            build = root / "build"
            (build / "examples").mkdir(parents=True)
            (build / "gammaboard").write_bytes(b"binary")
            (build / "gb").write_bytes(b"cli")
            with (
                patch.object(runner, "HARNESSES", harnesses),
                patch.object(
                    runner.importlib,
                    "import_module",
                    lambda name, package: type("M", (), dict(run=staticmethod(modules[name[1:]]))),
                ),
                patch.dict(bench.os.environ),
            ):
                completed = runner.execute(
                    "baseline", root / "out", build / "gammaboard", build / "examples", Path("python")
                )
            self.assertFalse(completed)
            results = json.loads((root / "out/summary.json").read_text())
            self.assertEqual(results["first"]["status"], "completed")
            self.assertEqual(results["second"]["status"], "failed")
            self.assertEqual(results["second"]["error"], "drifted")
            self.assertTrue(results["physics"]["status"].startswith("skipped"))
            self.assertIn("RuntimeError: drifted", (root / "out/second/failure.txt").read_text())
            summary = (root / "out/summary.md").read_text()
            self.assertIn("| 1 |", summary)
            self.assertIn("error: drifted", summary)
            index = (root / "out/report.html").read_text()
            self.assertIn("first/report.html", index)
            self.assertNotIn("second/report.html", index)

    def test_frontier_repetitions_rotate_and_reverse(self):
        from benchmarks import frontier

        points = list(range(6))
        orders = [frontier.repetition_order(points, r, 3) for r in range(3)]
        self.assertEqual(orders[0], [0, 1, 2, 3, 4, 5])
        self.assertEqual(orders[1], [1, 0, 5, 4, 3, 2])
        self.assertEqual(orders[2], [4, 5, 0, 1, 2, 3])
        self.assertTrue(all(sorted(o) == points for o in orders))

    def test_repeated_smoke_slots_keep_role_blocks_apart(self):
        from benchmarks import frontier

        slots = [0, 1] * 8
        loads = {0: 0.9, 1: 0.1}
        self.assertEqual(bench.by_load(slots, loads), [1] * 8 + [0] * 8)
        with patch.object(bench, "core_loads", return_value=loads):
            self.assertEqual(bench.idle_cpus(list(range(2)), 1), [1])
            self.assertEqual(bench.idle_cpus(slots, 10), [0, 0, 1, 1, 1, 1, 1, 1, 1, 1])
        # Infrastructure first, evaluators after: different CPUs once a CPU's slots run out.
        infrastructure, evaluators = frontier.worker_cpus(slots, loads, [1, 2], 8, 1)
        self.assertEqual((infrastructure, evaluators), ([1] * 8, [0, 0]))

    def test_frontier_evaluator_cores_cap_shared_cores(self):
        from benchmarks import frontier

        candidates = list(range(40))
        loads = {c: 0 for c in candidates}
        infrastructure, evaluators = frontier.worker_cpus(candidates, loads, [1, 128], 8, 16)
        self.assertEqual(infrastructure, list(range(8)))
        self.assertEqual(len(evaluators), 128)
        self.assertEqual(set(evaluators), set(range(8, 24)))


if __name__ == "__main__":
    unittest.main()
