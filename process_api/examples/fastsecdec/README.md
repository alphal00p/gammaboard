# FastSecDec reference integration

This independent Rust package adapts native FastSecDec sector kernels to
GammaBoard's Process API. GammaBoard owns Monte Carlo sampling, inverse-density
weights and accumulation; FastSecDec owns generation and pointwise evaluation.
Neither library needs source modifications. The service is built without native
GammaLoop or Symbolica features; the external worker has its own algebra stack.

## Reproduce

From a full GammaBoard Git checkout, with the native prerequisites below installed:

```bash
cd process_api/examples/fastsecdec
./reproduce.sh --output "$PWD/results/paper"
```

This builds the adapter and service from source, generates the integrands, runs the
standalone evaluator checker, and integrates both coordinate modes with 1,048,576
samples per case (four runs total). It exits nonzero on a failed check, failed
batch, unexpected sample count, or a coefficient more than six estimated standard
errors from its independent analytic value (absolute floor 2e-12).

The first build needs internet access and can take several minutes. Configure a
valid `SYMBOLICA_LICENSE` in your environment when required by your Symbolica
license/workload. No key is included in source or provenance. See
[Symbolica licensing](https://symbolica.io/license.html).

### Prerequisites

Prerequisites: Rust **1.99.0** (also in `rust-toolchain.toml`), Python 3.11+ with
`venv`/pip, PostgreSQL command-line tools (validated with 17), a C/C++ compiler, make, m4,
pkg-config and OpenSSL development libraries. GMP/MPFR/MPC development packages
are useful on distributions that provide them. `pg_ctl` and `initdb` must be on
PATH; the wrapper also checks `pg_config --bindir`. Run as a non-root user.

```bash
./reproduce.sh --output "$PWD/results/paper-native"
```

The wrapper runs Rust tests, builds the worker and a minimal GammaBoard service,
and creates a private Python environment with pinned NumPy. It uses this
checkout's service/client and a **Git-pinned FastSecDec dependency**, not a sibling
FastSecDec checkout. The adapter lockfile and root Cargo patches select its tested
algebra and graph dependencies; downstream Cargo workspaces do not inherit patches.

For a shorter smoke test:

```bash
./reproduce.sh --samples 16384 --mode both --seed 20261203 \
  --output "$PWD/results/smoke"
```

`--mode padded` and `--mode explicit` select one representation. The default is
`both`. Output directories must be empty. Use separate directories for independent
replicas; do not rerun until a statistical test happens to pass. The six-sigma
check is a bounded regression check, not a proof of uncertainty coverage.

## Scientific cases and domain representations

The massless one-loop triangle has on-shell external legs, spacelike invariant
`s=-1`, dimension `4-2*eps`, and measure `d^Dk/(i*pi^(D/2))`, without an extra
Euler-gamma multiplier. Its Laurent coefficients through the finite term are

```text
[-1, EulerGamma, pi^2/12 - EulerGamma^2/2].
```

The second case tests unequal sector dimensions using the endpoint identity

```text
J(eps) = integral_0^1 x^(eps-1)/(1+x) dx
       = 1/eps - integral_0^1 x^eps/(1+x) dx.
J(eps)^2 = 1/eps^2 - 2*ln(2)/eps + ln(2)^2 + pi^2/6 + O(eps).
```

Its analytic subtraction pieces are generated and compiled separately by
FastSecDec and combined with its public indexed-artifact API. This produces
native 1D and 2D kernels and a nonzero exact contribution. This is a dimension
transport fixture, not an additional physical Feynman graph.

The sector index is **one discrete coordinate**, with counting measure. Each
draw returns three Laurent coefficients from the selected sector. Both modes
sample sectors; neither sums all sectors at every point:

- `padded` (default): sample a common `D=max(d_s)` unit cube; evaluate sector `s`
  using its first `d_s` coordinates. Unused coordinates have unit volume.
- `explicit`: advertise a branching domain with each native `d_s`; batches carry
  variable-length rows and offsets. The exact branch has zero coordinates.

The mixed case therefore has row widths `[2,2,2]` in padded mode and `[1,2,0]` in
explicit mode. The exact branch is retained even when zero for compatibility.
All outer sampling weights, including sector probabilities, belong to GammaBoard.

For an existing instance, use the generated run cards or configure:

```toml
[evaluator]
kind = "process_evaluator"
command = ["/absolute/path/fastsecdec-worker"]
args = { artifact = "/absolute/path/triangle.fsd", coordinate_mode = "explicit" }
```

Generate artifacts with `fastsecdec-worker prepare PATH` or
`fastsecdec-worker prepare-dimension-fixture PATH`. Keep each artifact's
`.gammaboard.json` sidecar with it: identity is checked and missing sidecars fail.
The triangle additionally accepts positive `q2`, using exact Laurent homogeneity;
the mixed fixture only accepts `q2=1`. The adapter is scoped to these real,
three-coefficient examples, not arbitrary complex or higher-order artifacts.

## Outputs, cleanup and inspection

The reproduction directory contains:

- `summary.json`, `coefficients.csv`: estimates, uncertainties, references and pulls.
- `*.archive.json`: portable format-2 GammaBoard result archives.
- `*.checker.json`: process-protocol checks, including batching and JSON/binary output.
- `*.fsd`, `*.fsd.gammaboard.json`: generated native kernels and scientific metadata.
- `*.toml`: rendered run cards and instance configuration.
- `provenance.json`: binary/source/lockfile hashes, versions, seeds and accepted
  sample counts in the accompanying result records. No environment dump or license.
- `logs/`, `cleanup.json`: runtime diagnostics and confirmed shutdown status.

The script creates its own instance with free loopback ports, starts three workers,
and stops the whole owned instance on completion or failure. Successful runs remove
the database unless `--keep-instance` is given. Failed runs retain diagnostics.
Retained instances are stopped, not left consuming worker resources.

No browser is required. Import an archive into your normal dashboard with:

```bash
gb --instance /path/to/your-instance.toml run import-results \
  results/paper/fastsecdec-triangle-explicit.archive.json --name "FastSecDec paper result"
```

Imported results are read-only; they do not restore execution or full performance
history. `--keep-instance` users can also restart the recorded instance
with its matching binaries; a built GammaBoard frontend is needed for its dashboard.

## Paper release and development provenance

For a paper, freeze a **committed GammaBoard release** containing this directory
and cite that revision and the pinned FastSecDec revision. Archive the source,
reproduction outputs and a short reproduction README with a DOI.
Rerun from that release, not from a dirty development checkout. Cargo lockfiles pin Rust dependencies; system-library and tool versions are
recorded in the provenance. Different hosts need not produce bitwise identical
floating-point results.

Record AI assistance separately from scientific reproducibility: the exact model
identifier, task instructions, access to documentation and source examples, human
interventions, and validation criteria. This case demonstrates an AI-assisted
integration; it is not a controlled documentation-only usability experiment.
There is no need to rerun an AI agent to reproduce the numerical calculation.

The manual GitHub workflow `fastsecdec-reproduction.yml` runs this workflow
and uploads numerical evidence. Native unit tests can also be run
with `cargo test --locked --release --manifest-path Cargo.toml`.
