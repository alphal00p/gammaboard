import unittest

from benchmarks import amortization as a

DIRECT = dict(rate=106727.0, mean_evaluate_batch_seconds=0.0172)
# CI run 49177235847: a valid smoke window that held about four training
# generations, so accepted progress trailed evaluated by half a generation.
SHORT = dict(valid=True, adequate=False, rate=80520.8)


class AmortizationTests(unittest.TestCase):
    def test_inadequate_window_fails_unless_allowed(self):
        with self.assertRaisesRegex(ValueError, "inadequate"):
            a.comparison(DIRECT, SHORT)
        row = a.comparison(DIRECT, SHORT, allow_inadequate=True)
        self.assertFalse(row["adequate"])
        self.assertAlmostEqual(row["overhead_percent"], 100 * (106727.0 / 80520.8 - 1))

    def test_invalid_window_always_fails(self):
        for runner, direct in [
            (dict(SHORT, valid=False), DIRECT),
            (dict(SHORT, adequate=True), dict(DIRECT, rate=0.0)),
        ]:
            with self.assertRaisesRegex(ValueError, "invalid"):
                a.comparison(direct, runner, allow_inadequate=True)

    def test_adequate_window_is_recorded_as_adequate(self):
        self.assertTrue(a.comparison(DIRECT, dict(SHORT, adequate=True))["adequate"])


if __name__ == "__main__":
    unittest.main()
