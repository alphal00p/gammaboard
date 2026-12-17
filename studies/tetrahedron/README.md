# Tetrahedron: validation of output-space stratification

The curve `f(t) = (x, y, xy)`, `x = tanh(8 cos 2πt)`, `y = tanh(8 sin 2πt)`,
`t ∈ [0, 1)` integrates to zero in every component. Four Voronoi strata in
output space, centred on `(1,1,1)`, `(1,-1,-1)`, `(-1,1,-1)`, `(-1,-1,1)`, each
cover one quarter of the curve.

The experiment repeats two GammaBoard runs many times with fresh seeds and
compares three estimators of the same integral:

| | Estimator | Source |
| --- | --- | --- |
| A | ordinary importance sampling | [tetrahedron-unstratified.toml](../../resources/templates/runs/tetrahedron-unstratified.toml) |
| B | pooled estimator of the stratified draws | `pooled` comparison of the run below |
| C | post-stratified estimator | [tetrahedron-native.toml](../../resources/templates/runs/tetrahedron-native.toml) |

B and C are two readings of one inference stage: GammaBoard reconstructs B
from the per-stratum counts, means and second moments that C is built from
([Pooled comparison](../../docs/stratification.md#pooled-comparison-during-stratified-inference)).
They share every draw, weight and integrand value. A is a separate run with
the same budgets and Havana settings.

It answers two questions separately:

1. Does stratification beat ordinary adaptive importance sampling here? (A against C)
2. Does post-stratification remove the variance the paper predicts,
   `Var(B) − Var(C) ≃ (Σ_k I_k²/p_k − I²)/N`? (B against C)

## Reproduce

Requirements: the repository's development environment (Rust toolchain,
Python ≥ 3.11, PostgreSQL's `pg_ctl` and `initdb` on `PATH`); `nix develop`
provides all of them.

```bash
./reproduce.sh --smoke      # 4 small repetitions, about 2 minutes, checks the pipeline
./reproduce.sh              # the published run: 100 repetitions
./reproduce.sh --plot-only  # redo the analysis, table and figure from recorded repetitions
.venv/bin/python -m pytest -q .
```

`reproduce.sh` builds the release binaries, starts a private GammaBoard
instance in a temporary directory, runs the repetitions and writes everything
to `results/<config>/`. An interrupted run continues where it stopped: recorded
repetitions are never repeated. Results of another configuration in the same
folder are refused.

## Design

[configs/full.toml](configs/full.toml) sets 100 repetitions, 2^20 training and
2^17 inference samples per run, and the base seed. Each repetition trains both
proposals from scratch; inference draws fresh samples from the frozen proposal
with a fixed budget and no error-based stopping.

Repetition `r` uses the seeds `base_seed + 4r + {0, 1, 2, 3}` for ordinary
training, ordinary inference, stratified training and stratified inference.
Havana seeds Xoshiro256** through SplitMix64, so distinct seeds give
independent streams. With fixed seeds the results are bit-identical between
runs on the same build.

The run cards are the catalog cards, unchanged; only the seeds and the two
budgets are passed through their `replacements`.

## Files

| File | Role |
| --- | --- |
| [experiment.py](experiment.py) | Runs the repetitions on GammaBoard and records them |
| [analysis.py](analysis.py) | Reference integrals, prediction, statistics, bootstrap; no GammaBoard code |
| [report.py](report.py) | Writes the summary, table and figures |
| [test_analysis.py](test_analysis.py) | Tests of the analysis, seeds and card handling |

`results/<config>/` contains the files below. The repository keeps the first
two for the published run; `./reproduce.sh --plot-only` writes the others.

| File | Content |
| --- | --- |
| `repetitions.jsonl` | One line per repetition: seeds, A, B and C with reported errors, frozen stratum probabilities, attempts, matches and stratum means |
| `provenance.json` | Configuration, source revision, service build, PostgreSQL and Python versions of every session |
| `summary.json` | Every statistic with 68% and 95% bootstrap intervals, reference integrals, stratum diagnostics |
| `table.tex` | The LaTeX table |
| `figure.pdf`, `figure.png` | The estimates of every repetition |
| `geometry.pdf`, `geometry.png` | The curve in output space, coloured by stratum, with the stratum centres |

## Analysis

All statistics are in `analysis.statistics`; `summary.json` names them the same way.

- **Calibration.** For each estimator and component: the standard deviation
  `s` of the estimates over repetitions, the root mean square `σ̄` of the
  reported errors, their ratio (1 when calibrated), the bias, the fraction of
  repetitions within one reported error of zero (0.683 when calibrated and
  Gaussian), and the mean squared pull (1 when every repetition's own error is right).
- **Gain over ordinary sampling.** `s_A² / s²`.
- **Prediction.** The stratum integrals `I_k` come from Gauss–Legendre
  quadrature on each quarter of the curve and are checked against their
  symmetries and against a midpoint rule that classifies every point. Each
  repetition's prediction uses its own frozen probabilities `p_k`; the
  predictions are averaged over repetitions.
- **Two comparisons with the prediction.** `s_B² − s_C²` is the quantity the
  formula names, but a difference of two variances from 100 repetitions is
  noisy. Since B and C share their draws, `B − C` is, at leading order,
  uncorrelated with C and has exactly the predicted variance, so the mean of
  `(B − C)²` tests the same prediction far more sharply. Both are reported.
- **Uncertainties.** A bootstrap over whole repetitions (10 000 resamples,
  fixed seed), which keeps A, B, C and the prediction of a repetition together.

`analysis.load` refuses records with missing or non-finite values and checks
that B and C follow from the recorded stratum statistics. `experiment.py`
stops at the first run that fails, loses a batch or returns an unexpected
sample count, and keeps its instance for diagnosis; nothing is discarded silently.

The pooled reconstruction itself is production code and is tested against
direct accumulation, with misses and unequal stratum probabilities, in
[stratified.rs](../../src/evaluation/accumulator/stratified.rs).
