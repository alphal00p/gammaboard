import argparse
import contextlib
import io
import json
import tempfile
import unittest
from unittest.mock import patch
from pathlib import Path
from types import SimpleNamespace

from benchmarks.campaign_scaling import child_counts, compare, private


class CampaignScalingTests(unittest.TestCase):
    def test_fixture_writes_require_a_private_loopback_database(self):
        private("postgresql://postgres@127.0.0.1:5543/dashboard_bench_smoke")
        for address in [
            "postgresql://remote/dashboard_bench_smoke",
            "postgresql://127.0.0.1/production",
            "postgresql:///dashboard_bench_smoke",
        ]:
            with self.assertRaises(ValueError):
                private(address)
        self.assertEqual(child_counts("2:0"), (2, 0))
        self.assertEqual(child_counts("100:8"), (100, 8))
        for value in ["0:0", "2:3", "2:-1", "abc", "2:1:0"]:
            with self.assertRaises(argparse.ArgumentTypeError):
                child_counts(value)

    def test_historical_export_rejects_pruned_performance_sources(self):
        from benchmarks.dashboard_loading import export

        with patch("benchmarks.dashboard_loading.sql", return_value="14"):
            with self.assertRaisesRegex(
                ValueError, "task performance cannot be reconstructed"
            ):
                export(SimpleNamespace(source="unused"))

    def fixture(self, root):
        resources = [
            "controller",
            "overview_30",
            "overview_300",
            "overview_all",
            "diagnostics",
            "result_and_child_table",
            "observables",
            "child_catalog",
        ]
        for arm in ["baseline", "current"]:
            directory = root / arm / "http"
            directory.mkdir(parents=True)
            rows = []
            for phase, changed in [("cold", 2), ("warm", 0), ("changed", 1)]:
                for resource in resources:
                    rows.append(
                        dict(
                            arm=arm,
                            phase=phase,
                            total=2,
                            active=1,
                            repeat=0,
                            resource=resource,
                            seconds=0.01,
                            bytes=100,
                            refreshed_children=changed,
                        )
                    )
                    response = dict(
                        cursor=arm,
                        updates=[
                            dict(
                                panel=dict(
                                    entries=[
                                        dict(key="mean", value=1.0),
                                        dict(
                                            key="recorded_age",
                                            value=0 if arm == "baseline" else 10,
                                        ),
                                    ]
                                )
                            )
                        ],
                    )
                    (directory / f"{phase}-2-1-{resource}.json").write_text(
                        json.dumps(response)
                    )
            (directory / "requests.jsonl").write_text(
                "".join(json.dumps(row) + "\n" for row in rows)
            )

    def run_comparison(self, root):
        with contextlib.redirect_stdout(io.StringIO()):
            compare(SimpleNamespace(root=root))

    def test_custom_case_and_one_repetition_compare_without_database_dependencies(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            self.fixture(root)
            self.run_comparison(root)
            self.assertEqual(
                json.loads((root / "equivalence.json").read_text())["passed"], 21
            )
            self.assertEqual(len(json.loads((root / "timings.json").read_text())), 24)

    def test_changed_scientific_value_invalidates_the_previous_success_record(self):
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            self.fixture(root)
            self.run_comparison(root)
            path = root / "current/http/changed-2-1-observables.json"
            data = json.loads(path.read_text())
            data["updates"][0]["panel"]["entries"][0]["value"] = 2.0
            path.write_text(json.dumps(data))
            with self.assertRaises(AssertionError):
                self.run_comparison(root)
            self.assertFalse((root / "equivalence.json").exists())

    def test_missing_repetition_and_wrong_dirty_count_are_rejected(self):
        for invalid_count in [False, True]:
            with self.subTest(
                invalid_count=invalid_count
            ), tempfile.TemporaryDirectory() as name:
                root = Path(name)
                self.fixture(root)
                path = root / "current/http/requests.jsonl"
                rows = [json.loads(line) for line in path.read_text().splitlines()]
                if invalid_count:
                    next(
                        row
                        for row in rows
                        if row["phase"] == "warm" and row["resource"] == "diagnostics"
                    )["refreshed_children"] = 2
                else:
                    rows.pop()
                path.write_text("".join(json.dumps(row) + "\n" for row in rows))
                with self.assertRaises(AssertionError):
                    self.run_comparison(root)
