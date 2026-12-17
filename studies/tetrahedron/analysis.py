"""Statistics of the tetrahedron validation. No GammaBoard code is used here.

Estimators: A = ordinary importance sampling, B = pooled estimator of the
stratified draws, C = post-stratified estimator of the same draws.
Arrays are indexed [repetition, component] with components (x, y, z).
"""
import json

import numpy as np

COMPONENTS = ("x", "y", "z")
SHARPNESS = 8.0
# Stratum centres in GammaBoard's stratum order "0,0", "0,1", "1,0", "1,1".
CENTERS = np.array([[1, 1, 1], [1, -1, -1], [-1, 1, -1], [-1, -1, 1]], dtype=float)
EXACT = 0.0  # every component integrates to zero by symmetry


def integrand(t):
    x = np.tanh(SHARPNESS * np.cos(2 * np.pi * t))
    y = np.tanh(SHARPNESS * np.sin(2 * np.pi * t))
    return np.stack([x, y, x * y], axis=-1)


def stratum(values):
    """Index of the nearest centre."""
    distances = np.linalg.norm(values[..., None, :] - CENTERS, axis=-1)
    return distances.argmin(axis=-1)


def stratum_integrals(order=200):
    """I_k = integral of f(t) chi_k(t) over [0, 1), as an array [stratum, component].

    The curve stays in one stratum on each quarter of [0, 1), where it is
    smooth, so Gauss-Legendre quadrature on each quarter converges rapidly.
    """
    nodes, weights = np.polynomial.legendre.leggauss(order)
    integrals = np.zeros((len(CENTERS), len(COMPONENTS)))
    for quarter in range(4):
        values = integrand((quarter + (nodes + 1) / 2) / 4)
        strata = np.unique(stratum(values))
        if len(strata) != 1:
            raise ValueError(f"quarter {quarter} of the curve crosses strata {strata}")
        integrals[strata[0]] += weights @ values / 8
    return integrals


def predicted_variance_difference(probabilities, integrals, samples):
    """Leading-order Var(B) - Var(C) = (sum_k I_k^2 / p_k - I^2) / N.

    `probabilities` is [..., stratum]; the result is [..., component].
    """
    between = (integrals**2 / probabilities[..., None]).sum(axis=-2)
    return (between - integrals.sum(axis=0) ** 2) / samples


def load(records_file, samples):
    """The recorded repetitions as arrays, after checking they are consistent."""
    records = [json.loads(line) for line in records_file.read_text().splitlines()]
    records.sort(key=lambda record: record["repetition"])

    def column(kind, field):
        return np.array([record[kind][field] for record in records], dtype=float)

    data = {
        "A": column("ordinary", "estimate"),
        "A_error": column("ordinary", "error"),
        "B": column("stratified", "pooled_estimate"),
        "B_error": column("stratified", "pooled_error"),
        "C": column("stratified", "estimate"),
        "C_error": column("stratified", "error"),
        "probabilities": column("stratified", "probabilities"),
        "attempts": column("stratified", "attempts"),
        "matches": column("stratified", "matches"),
    }
    if not all(np.isfinite(values).all() for values in data.values()):
        raise ValueError("a recorded value is missing or not finite")
    stratum_means = column("stratified", "stratum_means")  # [repetition, stratum, component]
    check_same_draws(data, stratum_means, samples)
    data["prediction"] = predicted_variance_difference(
        data["probabilities"], stratum_integrals(), samples)
    return data


def check_same_draws(data, stratum_means, samples):
    """B and C must be two readings of the same per-stratum statistics.

    With m_k the recorded mean of p_k w f chi_k over the n_k attempts of
    stratum k: C = sum_k m_k and B = sum_k (n_k / N) m_k / p_k.
    """
    if not (data["attempts"].sum(axis=1) == samples).all():
        raise ValueError("stratum attempts do not add up to the inference budget")
    scale = data["attempts"] / (samples * data["probabilities"])
    pooled = (scale[..., None] * stratum_means).sum(axis=1)
    stratified = stratum_means.sum(axis=1)
    if not (np.allclose(pooled, data["B"], rtol=0, atol=1e-12)
            and np.allclose(stratified, data["C"], rtol=0, atol=1e-12)):
        raise ValueError("recorded estimates disagree with the recorded stratum statistics")


def statistics(data):
    """Every reported statistic, each as an array over components."""
    result = {}
    variance = {name: data[name].var(axis=0, ddof=1) for name in "ABC"}
    for name in "ABC":
        estimate, error = data[name], data[f"{name}_error"]
        rms_error = np.sqrt((error**2).mean(axis=0))
        result |= {
            f"{name}_mean": estimate.mean(axis=0),
            f"{name}_std": np.sqrt(variance[name]),
            f"{name}_rms_error": rms_error,
            # 1 when the reported errors describe the observed scatter.
            f"{name}_std_over_rms_error": np.sqrt(variance[name]) / rms_error,
            f"{name}_bias": estimate.mean(axis=0) - EXACT,
            f"{name}_coverage": (np.abs(estimate - EXACT) <= error).mean(axis=0),
            # Also 1 when calibrated, but each repetition is judged by its own
            # error, so this is sensitive to errors that fluctuate with the estimate.
            f"{name}_mean_square_pull": (((estimate - EXACT) / error) ** 2).mean(axis=0),
            f"{name}_variance_reduction_vs_A": variance["A"] / variance[name],
        }
    prediction = data["prediction"].mean(axis=0)
    # At leading order B - C is uncorrelated with C, so its mean square is the
    # variance difference itself. Both estimators are unbiased: no mean is subtracted.
    paired = ((data["B"] - data["C"]) ** 2).mean(axis=0)
    result |= {
        "variance_reduction_C_vs_B": variance["B"] / variance["C"],
        "variance_difference": variance["B"] - variance["C"],
        "predicted_variance_difference": prediction,
        "variance_difference_over_prediction": (variance["B"] - variance["C"]) / prediction,
        "paired_mean_square": paired,
        "paired_mean_square_over_prediction": paired / prediction,
    }
    return result


def bootstrap(data, resamples=10000, seed=0):
    """`statistics` of whole repetitions drawn with replacement.

    One index set is applied to every array, so A, B, C and the prediction of
    a repetition stay together. Returns arrays [resample, component].
    """
    rng = np.random.default_rng(seed)
    repetitions = len(data["A"])
    draws = []
    # A resample of very few repetitions (a smoke run) can have zero variance.
    with np.errstate(divide="ignore", invalid="ignore"):
        for _ in range(resamples):
            index = rng.integers(repetitions, size=repetitions)
            draws.append(statistics({name: values[index] for name, values in data.items()}))
    return {name: np.array([draw[name] for draw in draws]) for name in draws[0]}


def summary(data):
    """Each statistic with bootstrap intervals, plus stratum diagnostics."""
    values, draws = statistics(data), bootstrap(data)

    def interval(name, level):
        tail = (100 - level) / 2
        return np.percentile(draws[name], [tail, 100 - tail], axis=0).T.tolist()

    return {
        "components": list(COMPONENTS),
        "repetitions": len(data["A"]),
        "stratum_integrals": stratum_integrals().tolist(),
        "statistics": {
            name: {"value": value.tolist(), "interval_68": interval(name, 68.27),
                   "interval_95": interval(name, 95.45)}
            for name, value in values.items()
        },
        "strata": {
            "probability_mean": data["probabilities"].mean(axis=0).tolist(),
            "probability_min": data["probabilities"].min(axis=0).tolist(),
            "probability_max": data["probabilities"].max(axis=0).tolist(),
            "attempts_mean": data["attempts"].mean(axis=0).tolist(),
            "mismatch_rate_mean": (1 - data["matches"] / data["attempts"]).mean(axis=0).tolist(),
        },
    }
