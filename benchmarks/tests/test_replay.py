import json
import tempfile
import tomllib
import unittest
from pathlib import Path

try:
    from gammaboard_process import Domain, GenerationStatus

    from benchmarks.synthetic.replay_sampler import ReplaySampler
except ImportError:
    ReplaySampler = None


@unittest.skipIf(ReplaySampler is None, "requires process SDK and NumPy")
class ReplayTests(unittest.TestCase):
    def test_card_records_the_actual_queue_caps_and_preserves_the_venv_path(self):
        from benchmarks.synthetic.replay_suite import make_card
        from benchmarks.synthetic.suite import Case

        case = Case(
            "nlo-replay",
            "values",
            0,
            1000,
            2000,
            max_batch=8192,
            max_generation=65536,
            workers=19,
        )
        parsed = tomllib.loads(
            make_card(
                case,
                {"kind": "unit"},
                Path("/tmp/stream.json"),
                Path("/tmp/venv/bin/python"),
                Path("/tmp/replay.py"),
            )
        )
        self.assertEqual(
            parsed["sampler_aggregator_runner_params"]["queue"],
            {"max_batch_size": 8192, "max_generation_size": 65536},
        )
        self.assertEqual(
            parsed["task_queue"][0]["sampler"]["config"]["command"][0],
            "/tmp/venv/bin/python",
        )

    def test_stream_is_identical_across_windows_draw_sizes_and_restore(self):
        domain = Domain.from_dict(
            {
                "rectangular": {
                    "continuous_dims": 1,
                    "discrete_cardinalities": [2],
                    "strata_dims": 0,
                }
            }
        )
        data = {
            "stratification": None,
            "domain": domain.to_dict(),
            "samples": [
                {"continuous": [i / 40], "discrete": [i % 2], "sampler_weight": i + 1.0}
                for i in range(40)
            ],
        }
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "stream.json"
            path.write_text(json.dumps(data))
            for window in [0, 1, 5, 20]:
                for draw in [1, 3, 40]:
                    sampler = ReplaySampler(
                        domain=domain, path=str(path), window=window
                    )
                    weights, coordinates = [], []
                    pending = []
                    while True:
                        batch = sampler.generate(draw)
                        if batch is GenerationStatus.FINISHED:
                            break
                        if batch is GenerationStatus.WAITING:
                            from types import SimpleNamespace

                            for n in pending:
                                sampler.feedback(SimpleNamespace(values=[0] * n))
                            pending.clear()
                            continue
                        weights.extend(batch.weights.tolist())
                        coordinates.extend(batch.xs_continuous[:, 0].tolist())
                        if window:
                            pending.append(len(batch.weights))
                        sampler = ReplaySampler.from_snapshot(
                            snapshot=sampler.snapshot(),
                            domain=domain,
                            init_args={"path": str(path), "window": window},
                        )
                    self.assertEqual(weights, [i + 1.0 for i in range(40)])
                    self.assertEqual(coordinates, [i / 40 for i in range(40)])
                    self.assertEqual(sampler.returned, 40 if window else 0)


if __name__ == "__main__":
    unittest.main()
