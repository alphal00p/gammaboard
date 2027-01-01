# Integrating modulo rotations and scale

Use `symmetry_quotient` when the integrand of an evaluator does not change
under rotations of all its momenta, or only changes by a known power under a
common rescaling. The integral over those directions is known, so sampling
them only adds noise and training dimensions. The wrapper integrates them
analytically, evaluates the child at one point of each orbit, and offers the
sampler a domain with fewer continuous coordinates.

It works with any child whose continuous coordinates are `L ≥ 1`
three-momenta in Cartesian components, in the order
`k₁ₓ, k₁ᵧ, k₁_z, k₂ₓ, …`. The child returns the plain integrand `f(K)` of
`∫ d³k₁ … d³k_L f(K)`, without a parameterization Jacobian.

## Run card

```toml
[evaluator]
kind = "symmetry_quotient"
symmetry = "so2"              # "none" (default), "so2" or "so3"
axis = "z"                    # so2 only: "x", "y", "z" (default) or a vector [a, b, c]
projective_scale = false      # also divide out the overall scale
radial_scale = 1.0            # length scale of the radial map, or radius of the sphere
sphere_map = "exact_measure"  # or "smooth_angles"

[evaluator.verify]            # startup check; these are the defaults
enabled = true
samples = 3
max_branches = 64
allow_partial_branches = false
rtol = 1e-8
atol = 0.0
allow_zero_probes = false

[evaluator.child]
kind = "symbolica"
args = ["ax", "ay", "az", "bx", "by", "bz"]
source = { kind = "expression", expr = "exp(-(ax^2+ay^2+2*az^2+bx^2+by^2+bz^2))" }
```

Two settings state what the integrand satisfies:

- `symmetry`: every output component and histogram is unchanged when **all** momenta rotate
  together, about `axis` for `so2` and about any axis for `so3`. Only proper
  rotations count, so a parity-odd integrand such as one proportional to
  `k₁·(k₂×k₃)` may use `so3`. Decays at rest and vacuum integrals
  typically allow `so3`; two beams along `z` allow `so2` with `axis = "z"`.
- `projective_scale`: every component and histogram bin satisfies `f(λK) = λ^(−3L) f(K)` for
  `λ > 0`. This needs an integrand without masses, external scales or a radial
  regulator `h(|K|)` whose own integral is one; such a factor must be omitted.
  The wrapper then evaluates the child on the sphere `|K| = radial_scale` and
  returns the finite projective integral `∫ dΩ |K|^(3L) f(K)`.

With `symmetry = "none"` and `projective_scale = false` the wrapper passes
batches, results and the child's metadata through unchanged and checks nothing.

## Reduced domain

The sampler sees this many coordinates in the unit cube instead of `3L`:

| `symmetry` | `projective_scale = false` | `projective_scale = true` |
| --- | --- | --- |
| `none` | `3L` (pass-through) | `3L − 1` |
| `so2` | `3L − 1` | `3L − 2` |
| `so3`, `L = 1` | 1 | 0 |
| `so3`, `L ≥ 2` | `3L − 3` | `3L − 4` |

Discrete axes keep their labels, roles and indices, and each branch may have
its own `L`. The symmetry must hold on **every** branch: a sum over channels
may be symmetric although the single channels are not. A branch whose number
of continuous coordinates is not a positive multiple of three, and a child
domain with stratum axes, are rejected.

A domain without continuous coordinates, for `L = 1` under `so3` with
`projective_scale`, is one evaluation. Use `naive_monte_carlo` there, since
Havana needs a coordinate to train on.

## Coordinates

Every orbit has one representative with `k₁ = ρ₁ e₁ + z₁ a` and `ρ₁ ≥ 0` for
`so2` about the unit vector `a`, and with `k₁ = (0, 0, r₁)` and
`k₂ = (ρ₂, 0, z₂)`, `r₁, ρ₂ ≥ 0`, for `so3`. The remaining components form a
Euclidean vector `y` with `|y| = |K|`, and integrating over the orbit gives

| Group | `d^(3L)K` integrated over the orbit |
| --- | --- |
| `so2` | `2π ρ₁ dy` |
| `so3`, `L = 1` | `4π r₁² dr₁` |
| `so3`, `L ≥ 2` | `8π² r₁² ρ₂ dy` |

The first coordinate maps to the radius unless the scale is divided out:
`|K| = s t/(1 − t)` with `t = u^(1/3L)` and `s = radial_scale`. Its density is
finite and nonzero at the origin and grows like `|K|^(3L+1)`. An integrand that
falls off at least as fast as `|K|^(−3L−1)` therefore gives bounded
contributions at large momenta. Half of the uniform samples have `|K|` below
about `4.3 L s`. Start with `s` near `Q/(4L)` when the typical `|K|` is `Q`,
and tune it from there.

The other coordinates are hyperspherical angles of `y/|K|`, in which the
measure factorizes. They have no singular Jacobian: a vanishing `ρ₁`, `ρ₂` or
`r₁` carries zero or constant density.

- `exact_measure` inverts the cumulative distribution of each angle. The
  angular Jacobian is then constant, which is the better default.
- `smooth_angles` uses angles linear in the coordinates, so the map is
  analytic everywhere but its Jacobian `∏ sin^m φ` varies. Choose it for
  quadrature or for a method that exploits smoothness. With plain Monte Carlo
  an integrand constant on the sphere gets a second moment of 1.9, 12 or 167
  times its squared mean for `L` = 2, 3, 4 with `so3`, and 6, 76 or 1612 times
  with `so2` or `none`. The factor is a product over coordinates, which a
  Havana grid can learn. It is zero on the boundary of the cube. A sample in the
  interior whose density underflows or overflows is an error, which limits this map
  to moderate `L`. Only the coordinates 0 and 1 themselves belong to the boundary, and
  the density next to them is exact.

The measure of the whole sphere, `s^(3L)` times the area of the unit sphere in `3L`
dimensions, must be a normal double-precision number. This limits `radial_scale`
for many momenta, as the area itself underflows from about `L = 147` on. A domain
for which it is not representable is rejected. Only the product matters, so `L = 160`
works with `projective_scale`, `exact_measure` and `radial_scale = 4`.

## Startup check

A wrong symmetry gives a wrong result with a small error estimate, so the
wrapper tests the claim whenever the evaluator is built: by
`gb local run validate FILE --probe`, and on every evaluator worker. It compares all
output components and all histograms at random momenta with their values at rotated
and, for `projective_scale`, rescaled momenta. With both symmetries it also compares
momenta that are rotated and rescaled together, as rotations alone stay on the sphere
`|K| = radial_scale` and scales alone on the representatives. This is one batched child
call with unit weights. The build fails unless

```text
|f(K) − f(K′)| ≤ atol + rtol · scale
```

where `f(K′)` includes the factor `λ^(3L)` for a rescaled point. The `scale` is
`max(|f(K)|, |f(K′)|)`, and for the parts `real` and `imag` of a complex output the larger
modulus of the complex number, so that rounding noise in a vanishing imaginary part
passes. Outputs are complex if they come from a single `symbolica` expression or from
GammaLoop, or if the descriptor of the child declares a `scalar_projection` of the complex
number, such as `abs`. Otherwise `real` and `imag` are independent names, also beside a
projection that selects a `component`, and each component is compared on its own scale.
The message names the symmetry, the component or the histogram and bin, the probe,
its discrete path, both values and the tolerances.

The probes lie where the samples do: `K` is the representative that the wrapper itself
computes from random coordinates, and its rotated images are generic points of the orbit.
The radial coordinate is between 0.2 and 0.8, around the median radius `4.3 L s`, and the
angular ones are between 0.15 and 0.85. With `projective_scale` every `K` lies on the
sphere `|K| = radial_scale`. The comparison therefore also covers the special momenta at
which the child is evaluated later, such as `k₁ₓ = k₁ᵧ = k₂ᵧ = 0` for `so3`. A child that
divides by `|k₁⊥|`, returns zero on an axis or takes the other side of a branch cut there
fails the check, although it is symmetric at generic momenta.

All independent components are compared. For a single `symbolica` expression these are
`real` and `imag`, so it may be complex; `value` is its real part and is only defined if
`imag` vanishes. Named `symbolica` expressions are all compared, independently of each
other also if they are called `real` and `imag`.

What the probes cannot decide also fails the build:

- **Discrete branches.** Every path of the discrete axes is probed at least once, also if
  `samples` is smaller. A domain with more than `max_branches` paths is rejected.
  Raise `max_branches`, or set `allow_partial_branches = true` to probe only
  `samples` paths, spread evenly over the domain.
- **Vanishing integrands.** Zeros agree at every rotated or rescaled point and test
  nothing. On each probed discrete path at least one component, and at least one bin of
  every histogram, must be nonzero at one of the probes. Otherwise the message lists the
  paths and histograms. Adjust `radial_scale` or `seed`, or raise `samples`. If they
  vanish identically, as a histogram of events that one graph does not have, set
  `allow_zero_probes = true`, which turns the error into a warning for all of them.
  A child may offer observables without any histogram if its definition says so, as a
  GammaLoop state without configured observables does. A snapshot without histograms and
  without a definition counts as empty, and so does a histogram of the definition that a
  sparse contribution omits.
- **Absolute tolerance.** The check is relative by default and works for integrands
  of any magnitude. A positive `atol` must be below a thousandth of the largest
  probed value of each component and histogram that does not vanish.
- **Unreliable values.** A probe that the child reports as nonfinite or unstable, a
  nonfinite histogram entry, and values that overflow or underflow in the comparison
  are rejected. This includes a single component or bin that the factor `λ^(3L)` turns
  into zero, and a tolerance that overflows.

Raise `rtol` if the child itself is less precise than `1e-8`. `seed` selects other
momenta, for example if one hits a singular surface. `enabled = false` skips the
check. Use it only when the symmetry is established by other means.

The check is a test at a few points, not a proof. It cannot notice a violation
confined to a region that no probe reaches.

### Histograms

Each histogram must be symmetric as well: with `so2` about the beam, transverse
momentum and rapidity are safe and an azimuthal angle is not. With `so3`, an angle to a
fixed axis is not. With `projective_scale`, ratios and angles are safe, and bins in
absolute units are not.

If the child offers observables, the check compares every bin, including the underflow
and overflow bins. All outputs of the check must describe the same histograms, on every
probe and every discrete branch: the same names and definition, and for snapshots the same
edges, identifiers and labels of the bins, phase, transformation of the value and recorded
covariance. An output without any histogram or definition beside others that have one is
rejected as well, and so is a snapshot that does not match its own definition, for example
because it was rebinned, has another title or lacks a histogram.
`allow_zero_probes` does not change this. Return an empty histogram where a branch has no
entries.

One image says little about a histogram with few bins, as it often falls into the same
bin. Each probe therefore has several images:

- three rotations for `so2`, and for `so3` three half turns and a generic rotation. One
  probe detects every histogram that separates positive from negative values of a momentum
  component, or for `so2` of a component transverse to the axis;
- three scale factors, two of them up to three decades above and below one for `L ≤ 4`
  and less for more momenta. One probe detects bin edges in absolute units within about
  two decades of `radial_scale` for `L ≤ 4`;
- with both symmetries, as many other rotations, each combined with a scale factor.

Finer structure, such as a cut on a small part of the phase space, is only noticed by a
probe that reaches it. Raise `samples` for such histograms.

## Weights and observables

The density `J` of the orbit enters once. The host multiplies by the sampling
weight `W` as usual. Values are `f·J`; an `abs_sq` training projection is
formed from them, as `|f J|²`. Details report `J` in
`parameterization_jacobian`, multiplied by the child's own if it has one.

The child receives `W·J` as the weight of each point, with the factor
`symmetry_quotient_jacobian`. Sparse observable contributions therefore
already contain `J`, and unweighted snapshots are rescaled by it. GammaLoop
also bases its stability decisions on this weight. The points of the startup check have
weight one.

A nonzero value, density, weight or snapshot bin whose product with `J` is not
representable fails the batch. So does an unweighted snapshot with bin weights so small that their squares
underflow, below about `1e-154`, because its moments cannot be rescaled. Return
sparse contributions for integrands with such tails.

### Process workers

A [process worker](../process_api/protocol.md) receives these weights under the same rules
as without the wrapper. In the current protocol, requests for observables carry the
total weight of every point, `W·J`, and 1 in the startup check. The worker multiplies
its sparse contributions by it, once, and needs no knowledge of `J`. Requests without
observables carry no weights. A worker whose numerical decisions depend on the weight of
every point, such as a GammaLoop worker that selects its precision, needs the optional
`input_weights` capability of pull request #10. A host that negotiates it sends `W·J`
on every request, without a change to the wrapper.

## GammaLoop

A GammaLoop child must use momentum coordinates:

```toml
[evaluator]
kind = "symmetry_quotient"
symmetry = "so3"
radial_scale = 50.0

[evaluator.child]
kind = "gammaloop"
state_folder = "states/example"
momentum_space = true
```

GammaBoard rejects `momentum_space = false`, and observable components with
`projection = "abs_sq"`, because the square of a rescaled component is not the
rescaled square. Use `real` or `abs`. These settings cannot be seen inside a
[process worker](../process_api/README.md), whose author must ensure both.
`--state-folder` of `gb local batch replay` and the state checks apply to
the wrapped child.

`symmetry_quotient` cannot wrap another `symmetry_quotient`; set `symmetry`
and `projective_scale` in one wrapper instead.

## Deployment

Use a compatible GammaBoard build on every worker. The evaluator metadata
holds the settings with the unit vector of the axis, and the child's metadata
under `child`. Without any symmetry it is the child's metadata alone. Process children
are discovered once, when the run is prepared.
Samplers, grids and checkpoints refer to the reduced coordinates, so changing
any setting of the wrapper other than `verify` requires a new training.
