# Correlated views of one draw

Use `group_mean` when several evaluations belong to one Monte Carlo
observation. Examples include an antithetic pair and several orientations
of the same set of momenta. GammaBoard evaluates the child on each view,
averages the outputs and forms moments from the group mean.

Suppose a sampler produces 10,000 independent values of `x` and pairs
each one with `1 − x`. The run has 10,000 samples and 20,000 evaluations.
For `f(x) = x` each pair averages to 0.5, so the standard error is zero
at unit weight. If the two views are identical, averaging them leaves
the standard error unchanged. Counting both views as independent would
give an incorrect error in either example.

## Run card

```toml
[evaluator]
kind = "group_mean"
views = 2

[evaluator.child]
kind = "unit"
continuous_dims = 3
```

The child takes three coordinates, so the sampler supplies six
coordinates per draw. The sampler or a batch transform builds the
correlation. The evaluator wrapper only groups the coordinates. For
example, an antithetic sampler can supply the following packed point.

```text
[x, y, z, 1-x, 1-y, 1-z]
```

With `n` views and a child of width `d`, each point has exactly `n*d`
continuous coordinates, in view order. Sampling, materialization and
transforms all see this packed domain. A batch boundary or a checkpoint
cannot split a group. Use a positive integer for `views` and a child
with a continuous domain of positive width. Discrete branches, child
stratum prefixes and nested groups are unsupported.

## Weights, training and stopping

Each packed point has one sampling weight `W`. The contribution of the
draw is `W × mean(f₁, …, fₙ)`. The sampler must justify this expectation
under its proposal. For example, it suffices that every marginal has the
correct measure under the common weight. The wrapper cannot test this
assumption. Supply independent draws for conventional Monte Carlo
uncertainties.

The host applies `W` once to the compensated component means. It
projects the group mean for training and Voronoi classification.
For example, `training_projection = "abs"` trains on the absolute
value **after** cancellation. Sample budgets, error targets, feedback
lengths and sample counts refer to whole draws. A sample costs `n`
child evaluations.

GammaBoard adds a `group_view_share` weight factor of `1/n` to each
child point. Sparse FeynKit fills therefore carry `W/n`. The group
combines them with `combine_same_draw` before forming bin moments,
including when a view fills no bins. This also captures the covariance
of different views that fill the same bin. Dense per-view snapshots
and mismatched observable definitions fail explicitly. For a process
child, see [input weight negotiation](../process_api/protocol.md).

Choose linear components to average. GammaLoop observable components
must use `projection = "real"`. GammaBoard rejects their nonlinear
`abs` and `abs_sq` alternatives. For a process child, the author of
the evaluator is responsible for choosing appropriate components.
Details include the average of the child integrand values with the
individual parameterization Jacobians already applied.

For example, a native child can train on a difference across two
histograms. The state in this example defines a labelled `accepted`
bin and a separate normalization histogram.

```toml
[evaluator]
kind = "group_mean"
views = 3

[evaluator.child]
kind = "gammaloop"
state_folder = "states/example"
training_projection = { component = "residual" }

[evaluator.child.observable_components.residual]
observable = "numerator"
bins = [["accepted", 1.0], [{ observable = "denominator", bin = 0 }, -0.37]]
```

The child forms the difference from the same events for every view.
The scalar accumulator estimates its grouped mean and error. The
`gammaloop` accumulator can train on the difference while retaining
the complex estimate and individual histograms. See the
[bin selection rules](config.md).

## Numerical checks

GammaLoop uses the view weight `W/n` for its own precision decisions.
That may select a different precision from a standalone evaluation at
weight `W`. The product `W × (1/n)` can also differ by a rounding
step from a direct division. A nonzero weight whose share underflows
to zero is rejected.

When the child supports diagnostics, the wrapper requests them even
for values-only batches. A view reported as NaN or unstable fails the
batch. Otherwise a zero supplied in place of a failed view could leave
a large contribution from the surviving partner. A GammaLoop child
identifies such a view by row and point hash
([invalid native results](gammaloop-observables.md#invalid-native-results)).
A child with `reject_flagged_rows = true` fails the same batch itself, with
that setting as the reason; the grouped rejection does not depend on it.
A child with `zero_flagged_rows = true` zeroes the view but still reports it
in its diagnostics, so the group still fails the batch: zeroing one view of a
draw would leave its partners unpaired.
Precision escalations that finish successfully contribute normally. When diagnostics are
requested, `count_total` reports evaluations, while the accumulator
counts independent draws. A sparse histogram with a nonzero
`nan_value_count` also fails the batch because the child omitted a
fill before combining the views. A child without diagnostics can only
communicate failures through errors or invalid outputs.

The child's precision test applies to its own value. For example,
an absolute uncertainty of 0.1 in each of two terms of size one million
can matter greatly if their sum is close to one. Compensated summation
cannot restore precision lost by a child. Tighten child tolerances as
needed for the expected cancellation and compare common points with
higher precision. A per-view absolute tolerance can accumulate across
the views.

## Deployment

Use a compatible GammaBoard build on every worker. The evaluator
metadata nests the child metadata under `child`, alongside `kind` and
`views`. GammaLoop state inspection and process discovery extend to
the child. Each worker builds the child once per evaluator and reuses
it for every view. The [execution model](execution-model.md) describes
the surrounding evaluation contract.
