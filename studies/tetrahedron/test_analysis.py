"""Tests of the analysis and of the experiment's seed and card handling.

The pooled comparison itself is production code: its reconstruction from the
per-stratum statistics is tested against direct accumulation, with misses and
unequal stratum probabilities, in src/evaluation/accumulator/stratified.rs
(`pooled_reference_matches_direct_samples_through_merge_and_restore`).
"""
import tomllib

import numpy as np

import analysis
import experiment


def test_stratum_integrals_match_the_quoted_values_and_are_converged():
    integrals = analysis.stratum_integrals()
    assert np.allclose(integrals[0], [0.236137, 0.236137, 0.222274], atol=5e-7)
    assert np.allclose(integrals, analysis.stratum_integrals(order=60), rtol=0, atol=1e-14)


def test_stratum_integrals_have_the_symmetries_of_the_curve():
    integrals = analysis.stratum_integrals()
    # Each stratum integral is the first one with the signs of its centre.
    assert np.allclose(integrals, analysis.CENTERS * integrals[0], rtol=0, atol=1e-14)
    assert np.isclose(integrals[0, 0], integrals[0, 1], rtol=0, atol=1e-14)
    assert np.allclose(integrals.sum(axis=0), 0, atol=1e-14)


def test_stratum_integrals_agree_with_a_midpoint_rule_that_classifies_every_point():
    t = (np.arange(2_000_000) + 0.5) / 2_000_000
    values = analysis.integrand(t)
    strata = analysis.stratum(values)
    direct = np.array([(values * (strata == k)[:, None]).mean(axis=0) for k in range(4)])
    assert np.allclose(direct, analysis.stratum_integrals(), rtol=0, atol=1e-6)


def test_the_analysis_describes_the_integrand_of_the_run_card():
    card = tomllib.loads(experiment.CARDS["stratified"].read_text())
    assert card["replacements"]["sharpness"] == analysis.SHARPNESS
    assert card["evaluator"]["source"]["components"] == list(analysis.COMPONENTS)
    stratification = card["task_queue"][0]["sampler"]["config"]["stratification"]
    assert list(stratification["centers"]) == ["0,0", "0,1", "1,0", "1,1"]
    assert np.array_equal(list(stratification["centers"].values()), analysis.CENTERS)


def simulate(rng, probabilities, match_rate, repetitions, samples):
    """Pooled and post-stratified estimates accumulated sample by sample.

    Stratum k is requested with probability p_k. A request matches with
    probability `match_rate` and then yields p_k w f = a noisy value around
    k + 1; a miss counts as an attempt with value zero. So I_k = match_rate (k + 1).
    """
    strata = len(probabilities)
    requested = rng.choice(strata, size=(repetitions, samples), p=probabilities)
    matched = rng.random((repetitions, samples)) < match_rate
    values = matched * (requested + 1 + rng.normal(0, 0.3, (repetitions, samples)))
    pooled = (values / probabilities[requested]).mean(axis=1)
    stratified = sum(
        (values * (requested == k)).sum(axis=1) / (requested == k).sum(axis=1)
        for k in range(strata))
    integrals = match_rate * (np.arange(strata) + 1.0)
    return pooled, stratified, integrals


def test_variance_prediction_on_a_controlled_example_with_misses_and_unequal_probabilities():
    rng = np.random.default_rng(7)
    probabilities, samples = np.array([0.2, 0.5, 0.3]), 400
    pooled, stratified, integrals = simulate(rng, probabilities, 0.9, 40_000, samples)
    assert abs(pooled.mean() - integrals.sum()) < 5 * pooled.std() / np.sqrt(len(pooled))
    assert abs(stratified.mean() - integrals.sum()) < 5 * stratified.std() / np.sqrt(len(pooled))
    predicted = analysis.predicted_variance_difference(probabilities, integrals[:, None], samples)[0]
    assert np.isclose(pooled.var() - stratified.var(), predicted, rtol=0.05)
    assert np.isclose(((pooled - stratified) ** 2).mean(), predicted, rtol=0.05)


def synthetic_data(rng, repetitions):
    """Calibrated Gaussian estimates with scatter 3, 3 and 1 for A, B and C."""
    data = {"prediction": np.full((repetitions, 3), 8.0)}
    for name, scatter in [("A", 3.0), ("B", 3.0), ("C", 1.0)]:
        data[name] = rng.normal(0, scatter, (repetitions, 3))
        data[f"{name}_error"] = np.full((repetitions, 3), scatter)
    return data


def test_statistics_of_calibrated_estimates():
    result = analysis.statistics(synthetic_data(np.random.default_rng(3), 200_000))
    for name in "ABC":
        assert np.allclose(result[f"{name}_std_over_rms_error"], 1, atol=0.01)
        assert np.allclose(result[f"{name}_coverage"], 0.6827, atol=0.01)
        assert np.allclose(result[f"{name}_mean_square_pull"], 1, atol=0.02)
    assert np.allclose(result["C_variance_reduction_vs_A"], 9, rtol=0.02)
    assert np.allclose(result["variance_reduction_C_vs_B"], 9, rtol=0.02)
    assert np.allclose(result["variance_difference_over_prediction"], 1, atol=0.02)


def test_bootstrap_keeps_repetitions_paired_and_brackets_the_estimate():
    data = synthetic_data(np.random.default_rng(4), 100)
    data["B"] = data["C"] + 0.5  # a constant offset: the paired statistic has no scatter
    draws = analysis.bootstrap(data, resamples=200)
    assert np.allclose(draws["paired_mean_square"], 0.25)
    low, high = np.percentile(draws["C_std"], [2.5, 97.5], axis=0)
    assert ((low < 1) & (1 < high)).all()


def test_same_draws_check_rejects_estimates_that_do_not_follow_from_the_strata():
    probabilities = np.array([[0.2, 0.8]])
    attempts = np.array([[30.0, 70.0]])
    stratum_means = np.array([[[0.1], [0.4]]])
    data = {
        "probabilities": probabilities, "attempts": attempts,
        "C": np.array([[0.5]]),
        "B": np.array([[0.3 * 0.1 / 0.2 + 0.7 * 0.4 / 0.8]]),
    }
    analysis.check_same_draws(data, stratum_means, samples=100)
    data["B"] = data["B"] + 1e-6
    try:
        analysis.check_same_draws(data, stratum_means, samples=100)
    except ValueError:
        return
    raise AssertionError("an inconsistent pooled estimate was accepted")


def test_seeds_are_distinct_across_repetitions_and_roles():
    used = [seed for repetition in range(1000)
            for kind in experiment.seeds(5, repetition).values() for seed in kind.values()]
    assert len(set(used)) == len(used) == 4000


def test_card_overrides_only_the_named_replacements():
    template = experiment.CARDS["stratified"]
    original = tomllib.loads(template.read_text())
    changed = tomllib.loads(experiment.card(template, {"seed": 77, "train_samples": 4096}))
    assert changed["replacements"] == original["replacements"] | {"seed": 77, "train_samples": 4096}
    del changed["replacements"], original["replacements"]
    assert changed == original
